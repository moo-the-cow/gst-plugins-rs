// Copyright (C) 2020 Mathieu Duponchelle <mathieu@centricular.com>
// Copyright (C) 2023 François Laignel <francois@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::subclass::prelude::*;
use gst::{glib, prelude::*};

use aws_sdk_transcribestreaming as aws_transcribe;
use aws_sdk_transcribestreaming::error::ProvideErrorMetadata;
use aws_sdk_transcribestreaming::types;

use futures::channel::mpsc;
use futures::prelude::*;

use std::sync::{Arc, Mutex};

use super::imp::{Settings, Transcriber};
use super::CAT;

#[derive(Debug)]
pub struct TranscriberSettings {
    lang_code: types::LanguageCode,
    identify_lang: bool,
    lang_options: Option<String>,
    preferred_lang: Option<types::LanguageCode>,
    identify_multi_lang: bool,
    sample_rate: i32,
    vocabulary: Option<String>,
    vocabularies: Option<String>,
    vocabulary_filter: Option<String>,
    vocabulary_filters: Option<String>,
    vocabulary_filter_method: types::VocabularyFilterMethod,
    session_id: Option<String>,
    results_stability: types::PartialResultsStability,
}

impl TranscriberSettings {
    pub(super) fn from(settings: &Settings, sample_rate: i32) -> Self {
        let preferred_lang = settings
            .preferred_language
            .as_ref()
            .map(|pref_lang| pref_lang.as_str().into());

        TranscriberSettings {
            lang_code: settings.language_code.as_str().into(),
            identify_lang: settings.identify_language,
            lang_options: settings.language_options.clone(),
            preferred_lang,
            identify_multi_lang: settings.identify_multiple_languages,
            sample_rate,
            vocabulary: settings.vocabulary.clone(),
            vocabularies: settings.vocabularies.clone(),
            vocabulary_filter: settings.vocabulary_filter.clone(),
            vocabulary_filters: settings.vocabulary_filters.clone(),
            vocabulary_filter_method: settings.vocabulary_filter_method.into(),
            session_id: settings.session_id.clone(),
            results_stability: settings.results_stability.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TranscriptItem {
    pub pts: gst::ClockTime,
    pub duration: gst::ClockTime,
    pub lang_code: Option<types::LanguageCode>,
    pub content: String,
    pub is_punctuation: bool,
}

impl TranscriptItem {
    pub fn from(
        item: types::Item,
        lang_code: Option<types::LanguageCode>,
        lateness: gst::ClockTime,
        discont_offset: gst::ClockTime,
    ) -> Option<TranscriptItem> {
        let content = item.content?;

        let start_time =
            ((item.start_time * 1_000_000_000.0) as u64).nseconds() + lateness + discont_offset;
        let end_time =
            ((item.end_time * 1_000_000_000.0) as u64).nseconds() + lateness + discont_offset;

        gst::log!(CAT, "Discont offset is {discont_offset}");

        Some(TranscriptItem {
            pts: start_time,
            duration: end_time - start_time,
            lang_code,
            content,
            is_punctuation: matches!(item.r#type, Some(types::ItemType::Punctuation)),
        })
    }
}

#[derive(Clone)]
pub enum TranscriptEvent {
    Items(Arc<Vec<TranscriptItem>>),
    Eos,
}

impl From<Vec<TranscriptItem>> for TranscriptEvent {
    fn from(transcript_items: Vec<TranscriptItem>) -> Self {
        TranscriptEvent::Items(transcript_items.into())
    }
}

struct DiscontOffsetTracker {
    discont_offset: gst::ClockTime,
    last_chained_buffer_rtime: Option<gst::ClockTime>,
}

pub struct TranscriberStream {
    imp: glib::subclass::ObjectImplRef<Transcriber>,
    output: aws_transcribe::operation::start_stream_transcription::StartStreamTranscriptionOutput,
    lateness: gst::ClockTime,
    last_stable_end_time: f64,
    last_stable_is_punctuation: bool,
    discont_offset_tracker: Arc<Mutex<DiscontOffsetTracker>>,
}

impl TranscriberStream {
    pub async fn try_new(
        imp: &Transcriber,
        settings: TranscriberSettings,
        lateness: gst::ClockTime,
        buffer_rx: mpsc::Receiver<(gst::Buffer, gst::ClockTime)>,
    ) -> Result<Self, gst::ErrorMessage> {
        let client = {
            let aws_config = imp.aws_config.lock().unwrap();
            let aws_config = aws_config
                .as_ref()
                .expect("aws_config must be initialized at this stage");
            aws_transcribe::Client::new(aws_config)
        };

        let discont_offset_tracker = Arc::new(Mutex::new(DiscontOffsetTracker {
            discont_offset: gst::ClockTime::ZERO,
            last_chained_buffer_rtime: gst::ClockTime::NONE,
        }));

        let discont_offset_tracker_clone = discont_offset_tracker.clone();

        // Stream the incoming buffers chunked
        let chunk_stream = buffer_rx.flat_map(move |(buffer, running_time)| {
            let mut discont_offset_tracker = discont_offset_tracker_clone.lock().unwrap();
            if buffer.flags().contains(gst::BufferFlags::DISCONT) {
                if let Some(last_chained_buffer_rtime) = discont_offset_tracker.last_chained_buffer_rtime {
                    discont_offset_tracker.discont_offset += running_time.saturating_sub(last_chained_buffer_rtime);
                }
            }

            discont_offset_tracker.last_chained_buffer_rtime = Some(running_time);
            async_stream::stream! {
                let data = buffer.map_readable().unwrap();
                use aws_transcribe::{types::{AudioEvent, AudioStream}, primitives::Blob};
                for chunk in data.chunks(8192) {
                    yield Ok(AudioStream::AudioEvent(AudioEvent::builder().audio_chunk(Blob::new(chunk)).build()));
                }
            }
        });

        let mut transcribe_builder = client
            .start_stream_transcription()
            .media_sample_rate_hertz(settings.sample_rate)
            .media_encoding(types::MediaEncoding::Pcm)
            .enable_partial_results_stabilization(true)
            .partial_results_stability(settings.results_stability)
            .set_session_id(settings.session_id);

        // From the doc:
        //
        // > Note that you must include either LanguageCode or IdentifyLanguage or
        // > IdentifyMultipleLanguages in your request. If you include more than one
        // > of these parameters, your transcription job fails.
        //
        // https://docs.rs/aws-sdk-transcribestreaming/1.17.0/aws_sdk_transcribestreaming/operation/start_stream_transcription/builders/struct.StartStreamTranscriptionFluentBuilder.html#method.identify_language
        if settings.identify_lang || settings.identify_multi_lang {
            transcribe_builder = transcribe_builder
                .set_language_options(settings.lang_options)
                .set_preferred_language(settings.preferred_lang)
                .identify_language(!settings.identify_multi_lang)
                .identify_multiple_languages(settings.identify_multi_lang)
                .set_vocabulary_names(settings.vocabularies);

            if let Some(vocabulary_filters) = settings.vocabulary_filters {
                transcribe_builder = transcribe_builder
                    .vocabulary_filter_names(vocabulary_filters)
                    .vocabulary_filter_method(settings.vocabulary_filter_method);
            }
        } else {
            transcribe_builder = transcribe_builder
                .language_code(settings.lang_code)
                .set_vocabulary_name(settings.vocabulary);

            if let Some(vocabulary_filter) = settings.vocabulary_filter {
                transcribe_builder = transcribe_builder
                    .vocabulary_filter_name(vocabulary_filter)
                    .vocabulary_filter_method(settings.vocabulary_filter_method);
            }
        }

        let output = transcribe_builder
            .audio_stream(chunk_stream.into())
            .send()
            .await
            .map_err(|err| {
                let err = format!("Transcribe ws init error: {err}: {}", err.meta());
                gst::error!(CAT, imp: imp, "{err}");
                gst::error_msg!(gst::LibraryError::Init, ["{err}"])
            })?;

        Ok(TranscriberStream {
            imp: imp.ref_counted(),
            output,
            lateness,
            last_stable_end_time: 0.0f64,
            last_stable_is_punctuation: false,
            discont_offset_tracker,
        })
    }

    pub async fn next(&mut self) -> Result<TranscriptEvent, gst::ErrorMessage> {
        let lang_code = self.output.language_code().cloned();

        loop {
            let event = self
                .output
                .transcript_result_stream
                .recv()
                .await
                .map_err(|err| {
                    let err = format!("Transcribe ws stream error: {err}: {}", err.meta());
                    gst::error!(CAT, imp: self.imp, "{err}");
                    gst::error_msg!(gst::LibraryError::Failed, ["{err}"])
                })?;

            let Some(event) = event else {
                gst::debug!(CAT, imp: self.imp, "Transcriber loop sending EOS");
                return Ok(TranscriptEvent::Eos);
            };

            if let types::TranscriptResultStream::TranscriptEvent(transcript_evt) = event {
                if let Some(result) = transcript_evt
                    .transcript
                    .and_then(|transcript| transcript.results)
                    .and_then(|mut results| results.drain(..).next())
                {
                    gst::trace!(CAT, imp: self.imp, "Received: {result:?}");

                    if let Some(alternative) = result
                        .alternatives
                        .and_then(|mut alternatives| alternatives.drain(..).next())
                    {
                        if let Some(items) = alternative.items {
                            let ready_items = self.get_ready_transcript_items(
                                items,
                                result.language_code.or_else(|| lang_code.clone()),
                            );

                            if !ready_items.is_empty() {
                                return Ok(ready_items.into());
                            }
                        }
                    }
                }
            } else {
                gst::warning!(
                    CAT,
                    imp: self.imp,
                    "Transcribe ws returned unknown event: consider upgrading the SDK"
                )
            }
        }
    }

    /// Builds a list from the provided stable items.
    fn get_ready_transcript_items(
        &mut self,
        items: Vec<types::Item>,
        lang_code: Option<types::LanguageCode>,
    ) -> Vec<TranscriptItem> {
        let mut output = vec![];

        // With language identification, we can receive several non-partial sub-segment
        // results for individual sentences. E.g. starting from a segment with 3 sentences:
        //
        // - ... several partial results with some stabilized items.
        // - partial result with all stable items for the segment (3 sentences).
        // - non-partial sub-segment result with items & timestamps from 1st sentence.
        // - non-partial sub-segment result with items & timestamps from 2nd sentence.
        // - non-partial sub-segment result with items & timestamps from 3nd sentence.
        //   end_time matches the end_time of the last stable item.
        // - partial result for next segment...
        //
        // Also had the case of a non-partial segment followed by the same
        // segment flagged as partial.
        //
        // We can't expect the items sequence to be stable anymore and skip already
        // processed items based on the partial_index. The approach here consists in
        // using the item timestamp to determine which item should be skipped.

        for item in items {
            if !item.stable().unwrap_or(false) {
                break;
            }

            if item.start_time < self.last_stable_end_time {
                gst::trace!(CAT, imp: self.imp, "Skipping earlier item starting @ {}", item.start_time);
                continue;
            }

            let is_punctuation = item
                .r#type()
                .map_or(false, |typ| *typ == types::ItemType::Punctuation);
            if is_punctuation && self.last_stable_is_punctuation {
                gst::trace!(CAT, imp: self.imp, "Skipping punctuation {:?} because last item is a punctuation too", item.content);
                continue;
            }

            let discont_offset = self.discont_offset_tracker.lock().unwrap().discont_offset;
            let end_time = item.end_time;

            let Some(item) =
                TranscriptItem::from(item, lang_code.clone(), self.lateness, discont_offset)
            else {
                continue;
            };

            gst::debug!(
                CAT,
                imp: self.imp,
                "Item is ready for queuing: {}, PTS {}, lang {:?}",
                item.content,
                item.pts,
                item.lang_code,
            );

            self.last_stable_end_time = end_time;
            self.last_stable_is_punctuation = is_punctuation;

            output.push(item);
        }

        output
    }
}
