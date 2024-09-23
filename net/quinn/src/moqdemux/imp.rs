// Copyright (C) 2025, Asymptotic Inc.
//      Author: Sanchayan Maity <sanchayan@asymptotic.io>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

// Implements a track/object/group demuxer as per the following specification
// https://datatracker.ietf.org/doc/draft-ietf-moq-transport/
//
// QUIC connection or WebTransport session is shared with `quinnquicsrc`
// or `quinnwtclientsrc` upstream. MoQ Control messages require a
// bi-directional stream. This bi-directional stream is the Control
// channel and all Control messages are exchanged on this stream.
// This bi-directional stream & all control messages are handled
// here.
//
// Actual media is always send on a uni-directional stream by the
// MoQ relay which is handled by either the QUIC or WebTransport
// element upstream.
//
// Once the setup or Subscription is complete in MoQ speak, media
// will always be received on uni-directional stream by the source
// upstream. Data received by the source will then be demuxed
// into MoQ tracks based on their subscribe IDs. We do not allow
// specifying these IDs, at least not yet.
//
// This demultiplexer is not a demultiplexer in the traditional sense
// like other container demuxers but forwards the media coming in MoQ
// tracks, groups or objects downstream on the respective pad created
// for each track.

use crate::quinnconnection::*;
use crate::quinnquicmeta::QuinnQuicMeta;
use crate::quinnquicquery::*;
use crate::reader::Reader;
use crate::utils::{wait, WaitError, CONNECTION_CLOSE_CODE, CONNECTION_CLOSE_MSG, RUNTIME};
use crate::writer::Writer;
use crate::{common::*, utils};
use bytes::{Buf, BytesMut};
use gst::{glib, prelude::*, subclass::prelude::*};
use moq_transport::data::{
    Datagram, ObjectStatus, StreamHeader, StreamHeaderType, SubgroupHeader, SubgroupObject,
    SubgroupObjectExt,
};
use moq_transport::{coding::*, *};
use quinn::{Connection, VarInt};
use std::collections::{hash_map, HashMap};
use std::{
    io::{self, Cursor, Read},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        mpsc::{channel, Receiver, Sender},
        LazyLock, Mutex,
    },
    thread::{spawn, Builder, JoinHandle},
};
use tokio::sync::oneshot;
use url::Url;
use web_transport_quinn::Session;

static CTRL_HANDLER_THREAD: &str = "ctrl-msg-handler";
static STREAM_CLOSE_HANDLER_THREAD: &str = "stream-close-handler";

static CATALOG_SUBSCRIBE_ID: u64 = 0;
static CATALOG_TRACK_NAME: &str = ".catalog";
static DEFAULT_MOQ_SCHEME: &str = "moqt";

// Below defaults are for testing with moq-rs-ietf.
static DEFAULT_MOQ_TRACK_NAMESPACE: &str = "bbb";
static DEFAULT_MOQ_RELAY_ADDR: &str = "127.0.0.1";
static DEFAULT_MOQ_RELAY_PORT: u16 = 4443;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "moqdemux",
        gst::DebugColorFlags::empty(),
        Some("Media over QUIC Demuxer"),
    )
});

fn parse_catalog(buffer: &mut gst::Buffer) -> Result<moq_catalog::Root, gst::ErrorMessage> {
    let buffer_mut = buffer.get_mut().ok_or(gst::error_msg!(
        gst::ResourceError::Failed,
        ["Failed to get buffer as mutable"]
    ))?;

    let map = buffer_mut.map_readable().map_err(|err| {
        gst::error_msg!(
            gst::ResourceError::Failed,
            ["Failed to map buffer as readable: {err:?}"]
        )
    })?;

    let catalog: moq_catalog::Root = serde_json::from_slice(map.as_slice()).map_err(|err| {
        gst::error_msg!(
            gst::ResourceError::Failed,
            ["Failed to parse Catalog: {err:?}"]
        )
    })?;

    Ok(catalog)
}

struct TrackReader {
    buffer: BytesMut,
    stream_id: u64,
    // Valid only after Header is parsed
    subscribe_id: u64,
    stream_header: Option<StreamHeader>,
    subgroup_header: Option<SubgroupHeader>,
    has_extension_headers: bool,
    pending_payload_length: usize,
}

impl TrackReader {
    fn new(stream_id: u64) -> Self {
        Self {
            buffer: BytesMut::with_capacity(1024),
            subscribe_id: 0,
            stream_id,
            stream_header: None,
            subgroup_header: None,
            has_extension_headers: false,
            pending_payload_length: 0,
        }
    }

    fn push_buffer(
        &mut self,
        buffer: &mut gst::Buffer,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        if buffer.size() == 0 {
            return Ok(gst::FlowSuccess::Ok);
        }

        let buffer_mut = buffer.get_mut().ok_or(gst::FlowError::Error)?;
        let map = buffer_mut
            .map_readable()
            .map_err(|_| gst::FlowError::Error)?;
        let buffer_slice = map.as_slice();

        self.buffer.extend_from_slice(buffer_slice);

        gst::trace!(
            CAT,
            "Added buffer of {} bytes, current buffer size: {}",
            buffer_slice.len(),
            self.buffer.len()
        );

        // Try to parse the header right away
        if self.stream_header.is_none() || self.subgroup_header.is_none() {
            self.parse_header();
        }

        Ok(gst::FlowSuccess::Ok)
    }

    fn recv_group(&mut self) -> Option<gst::Buffer> {
        if self.buffer.is_empty() {
            return None;
        }

        if self.pending_payload_length != 0 && self.buffer.len() < self.pending_payload_length {
            // Accumulate Object
            gst::trace!(
                CAT,
                "Accumulating Object: {}, Current length: {}, Stream: {}",
                self.pending_payload_length,
                self.buffer.len(),
                self.stream_id
            );
            return None;
        }

        let mut buffer = BytesMut::new();

        loop {
            if self.pending_payload_length != 0 {
                gst::trace!(CAT, "Accumulated Object: {}", self.pending_payload_length);
                buffer.extend_from_slice(&self.buffer[..self.pending_payload_length]);
                self.buffer.advance(self.pending_payload_length);
                self.pending_payload_length = 0;
            }

            let mut cursor = io::Cursor::new(&self.buffer);

            let decode_result = if self.has_extension_headers {
                SubgroupObjectExt::decode(&mut cursor).map(|obj| obj.payload_length)
            } else {
                SubgroupObject::decode(&mut cursor).map(|obj| obj.payload_length)
            };

            match decode_result {
                Ok(payload_length) => {
                    self.buffer.advance(cursor.position() as usize);

                    if payload_length == 0 {
                        break;
                    }

                    if self.buffer.len() < payload_length {
                        self.pending_payload_length = payload_length;
                        break;
                    }

                    buffer.extend_from_slice(&self.buffer[..payload_length]);
                    self.buffer.advance(payload_length);
                }
                Err(DecodeError::More(required)) => {
                    gst::trace!(CAT, "Need more data {}", self.buffer.len() + required);
                    break;
                }
                Err(err) => {
                    gst::error!(CAT, "Error decoding object: {err}");
                    break;
                }
            }
        }

        if buffer.is_empty() {
            None
        } else {
            let gst_buffer = gst::Buffer::from_mut_slice(Vec::from(buffer));
            gst::trace!(CAT, "Returning Object of size: {}", gst_buffer.size());
            Some(gst_buffer)
        }
    }

    fn parse_header(&mut self) {
        if self.buffer.is_empty() {
            return;
        }

        if self.stream_header.is_none() {
            gst::trace!(
                CAT,
                "TrackReader parsing stream header for stream id: {}",
                self.stream_id
            );

            let mut cursor = io::Cursor::new(&self.buffer);

            match StreamHeader::decode(&mut cursor) {
                Ok(stream_header) => {
                    gst::trace!(CAT, "StreamHeader: {stream_header:?}");

                    if stream_header.header_type.is_fetch() {
                        unimplemented!("Stream type Fetch is not supported");
                    }

                    assert!(stream_header.header_type.is_subgroup());

                    self.has_extension_headers = stream_header.header_type.has_extension_headers();
                    if let Some(subgroup_header) = stream_header.subgroup_header.as_ref() {
                        self.subscribe_id = subgroup_header.track_alias;
                        self.subgroup_header = Some(subgroup_header.clone());
                    }
                    self.stream_header = Some(stream_header);

                    self.buffer.advance(cursor.position() as usize);
                }
                Err(DecodeError::More(required)) => {
                    gst::trace!(CAT, "Need more data {}", self.buffer.len() + required);
                }
                Err(err) => {
                    gst::error!(
                        CAT,
                        "StreamHeader parsing error: {err} for stream id: {}",
                        self.stream_id
                    );
                }
            }
        }

        if self.stream_header.is_some() && self.subgroup_header.is_none() {
            let mut cursor = io::Cursor::new(&self.buffer);

            match SubgroupHeader::decode(
                self.stream_header.as_ref().unwrap().header_type,
                &mut cursor,
            ) {
                Ok(s) => {
                    self.subscribe_id = s.track_alias;
                    self.subgroup_header = Some(s);
                    self.buffer.advance(cursor.position() as usize);
                }
                Err(DecodeError::More(required)) => {
                    gst::trace!(CAT, "Need more data {}", self.buffer.len() + required);
                }
                Err(err) => {
                    gst::error!(CAT, "Error decoding SubgroupHeader: {err}");
                }
            }
        }
    }

    fn decode(&mut self) -> Option<gst::Buffer> {
        if self.buffer.is_empty() {
            gst::trace!(
                CAT,
                "TrackReader decode, buffer empty for stream id: {}",
                self.stream_id
            );
            return None;
        }

        gst::trace!(CAT, "TrackReader decode for stream id: {}", self.stream_id);

        if self.stream_header.is_none() || self.subgroup_header.is_none() {
            self.parse_header();
            None
        } else {
            self.recv_group()
        }
    }
}

struct InitTrackReader {
    track_namespace: TrackNamespace,
    subscribe_id: u64,

    catalog_parsed: bool,
    init_tracks_done: bool,

    moq_catalog: moq_catalog::Root,

    init_track_buffer: HashMap<u64, gst::Buffer>,
    track_to_init_track_map: HashMap<String, u64>,
    track_subscribe_ids: HashMap<u64, String>,
    track_caps: HashMap<u64, gst::Caps>,
    init_track_subscribe_ids: Vec<u64>,
}

impl InitTrackReader {
    fn new(track_namespace: TrackNamespace) -> Self {
        // Rust complains if this is not initialised, so just use
        // some bogus for now: moq_catalog does not provide a default.
        let moq_catalog: moq_catalog::Root = moq_catalog::Root {
            version: 0,
            streaming_format: 0,
            streaming_format_version: "".to_string(),
            streaming_delta_updates: false,
            common_track_fields: moq_catalog::CommonTrackFields::default(),
            tracks: Vec::new(),
        };

        Self {
            track_namespace,
            subscribe_id: CATALOG_SUBSCRIBE_ID + 1,

            catalog_parsed: false,
            init_tracks_done: false,

            moq_catalog,
            init_track_buffer: HashMap::new(),
            track_to_init_track_map: HashMap::new(),
            track_subscribe_ids: HashMap::new(),
            track_caps: HashMap::new(),
            init_track_subscribe_ids: Vec::new(),
        }
    }

    fn init_tracks_done(&self) -> bool {
        self.catalog_parsed && self.init_tracks_done
    }

    fn build_init_track_msgs(&mut self) -> Vec<message::Message> {
        let mut subscribe_msgs: Vec<message::Message> = Vec::new();
        let mut observed_tracks: Vec<String> = Vec::new();
        let mut last_subscribe_id: u64 = 0;

        for track in &self.moq_catalog.tracks {
            let init_track = track
                .init_track
                .as_ref()
                .expect("Init track should be present")
                .clone();
            let track_name = track.name.clone();

            if !observed_tracks.contains(&init_track) {
                let subscribe_msg: message::Message = message::Subscribe {
                    id: self.subscribe_id,
                    track_namespace: self.track_namespace.clone(),
                    track_name: init_track.clone(),
                    subscriber_priority: 0,
                    group_order: message::GroupOrder::Publisher,
                    forward: false,
                    filter_type: message::FilterType::AbsoluteStart,
                    start_location: Some(Location {
                        group_id: 0,
                        object_id: 0,
                    }),
                    end_group_id: None,
                    params: Default::default(),
                }
                .into();

                subscribe_msgs.push(subscribe_msg);

                self.init_track_subscribe_ids.push(self.subscribe_id);
                last_subscribe_id = self.subscribe_id;
                self.subscribe_id += 1;

                observed_tracks.push(init_track.clone());
            }

            gst::info!(
                CAT,
                "Init track: {}, subscribe id: {} for track: {}",
                init_track,
                last_subscribe_id,
                track_name
            );

            self.track_to_init_track_map
                .insert(track_name, last_subscribe_id);
        }

        subscribe_msgs
    }

    fn build_track_subscribe_msgs(&mut self) -> Vec<message::Message> {
        let mut subscribe_msgs = Vec::new();

        for track in &self.moq_catalog.tracks {
            let track_name = track.name.clone();
            let codec_mime = track
                .selection_params
                .codec
                .clone()
                .expect("Expect codec mime to be valid");
            let caps = gst_pbutils::codec_utils_caps_from_mime_codec(&codec_mime)
                .expect("Expect caps from codec mime to be valid");

            let subscribe_msg: message::Message = message::Subscribe {
                id: self.subscribe_id,
                track_namespace: self.track_namespace.clone(),
                track_name: track_name.clone(),
                subscriber_priority: 0,
                group_order: message::GroupOrder::Ascending,
                forward: true,
                filter_type: message::FilterType::AbsoluteStart,
                start_location: Some(Location {
                    group_id: 0,
                    object_id: 0,
                }),
                end_group_id: None,
                params: Default::default(),
            }
            .into();

            gst::debug!(
                CAT,
                "Sending Subscribe for track {} with subscribe id: {}",
                track.name.clone(),
                self.subscribe_id
            );

            subscribe_msgs.push(subscribe_msg);

            self.track_subscribe_ids
                .insert(self.subscribe_id, track_name);
            self.track_caps.insert(self.subscribe_id, caps);

            self.subscribe_id += 1;
        }

        subscribe_msgs
    }

    fn push(
        &mut self,
        subscribe_id: u64,
        buffer: &mut gst::Buffer,
    ) -> Result<Option<Vec<message::Message>>, gst::ErrorMessage> {
        if subscribe_id == CATALOG_SUBSCRIBE_ID {
            match parse_catalog(buffer) {
                Ok(catalog) => {
                    gst::info!(CAT, "Parsed Catalog: {catalog:?}");

                    if let Some(ref p) = catalog.common_track_fields.packaging {
                        if *p == moq_catalog::TrackPackaging::Loc {
                            return Err(gst::error_msg!(
                                gst::ResourceError::Failed,
                                ["Only Cmaf packaging is implemented"]
                            ));
                        }
                    }

                    self.moq_catalog = catalog;
                    self.catalog_parsed = true;
                }
                Err(err) => {
                    return Err(gst::error_msg!(
                        gst::ResourceError::Failed,
                        ["Failed to parse catalog: {err:?}"]
                    ));
                }
            }

            gst::debug!(CAT, "Subscribe to Init tracks");

            return Ok(Some(self.build_init_track_msgs()));
        }

        if self.init_track_subscribe_ids.contains(&subscribe_id) {
            self.init_track_buffer.insert(subscribe_id, buffer.clone());

            gst::info!(
                CAT,
                "Got init track buffer with subscribe id: {subscribe_id}",
            );

            if self.init_track_subscribe_ids.len() == self.init_track_buffer.len() {
                gst::info!(CAT, "Received all init tracks");
                self.init_tracks_done = true;

                gst::debug!(CAT, "Subscribe to Tracks");

                return Ok(Some(self.build_track_subscribe_msgs()));
            }

            return Ok(None);
        }

        Err(gst::error_msg!(
            gst::ResourceError::Failed,
            ["Unexpected InitTrackReader state"]
        ))
    }

    fn get_init_track_buffer(&self, subscribe_id: u64) -> gst::Buffer {
        let track_name = self.track_subscribe_ids.get(&subscribe_id).unwrap();
        let init_track_subscribe_id = self.track_to_init_track_map.get(track_name).unwrap();

        gst::trace!(
            CAT,
            "Getting Init Track buffer for track: {}, Init track subscribe id: {}",
            track_name,
            init_track_subscribe_id
        );

        let init_track_buffer = self
            .init_track_buffer
            .get(init_track_subscribe_id)
            .expect("Expect Init track buffer to be valid here");

        gst::trace!(
            CAT,
            "Returning init track buffer for subscribe id: {}",
            subscribe_id
        );

        init_track_buffer.clone()
    }

    fn get_caps_for_track(&self, subscribe_id: u64) -> gst::Caps {
        self.track_caps
            .get(&subscribe_id)
            .cloned()
            .expect("Expect caps to be present for track")
    }
}

struct Started {
    session: Session,
    writer: Writer,
    thread_quit: Option<oneshot::Sender<()>>,
    ctrl_handler: Option<JoinHandle<()>>,
    // Subscribe ID/Track -> Pad
    pad_map: HashMap<u64 /* Subscribe ID */, gst::Pad>,
    // Stream ID -> Track Reader
    track_map: HashMap<u64, TrackReader>,
    init_track_reader: InitTrackReader,

    stream_close_tx: Option<Sender<u64>>,
    stream_close_handler: Option<JoinHandle<()>>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Default)]
enum State {
    #[default]
    Stopped,
    Started(Started),
}

#[derive(Debug)]
struct Settings {
    timeout: u32,
    namespace: TrackNamespace,
    url: Url,
}

impl Default for Settings {
    fn default() -> Self {
        let relay_url = Url::parse(
            format!(
                "{}://{}:{}/{}",
                DEFAULT_MOQ_SCHEME,
                DEFAULT_MOQ_RELAY_ADDR,
                DEFAULT_MOQ_RELAY_PORT,
                DEFAULT_MOQ_TRACK_NAMESPACE
            )
            .as_str(),
        )
        .unwrap();

        Settings {
            timeout: DEFAULT_TIMEOUT,
            namespace: TrackNamespace::from_utf8_path(DEFAULT_MOQ_TRACK_NAMESPACE),
            url: relay_url,
        }
    }
}

pub struct MoqDemux {
    canceller: Mutex<utils::Canceller>,
    settings: Mutex<Settings>,
    sinkpad: gst::Pad,
    state: Mutex<State>,
}

impl GstObjectImpl for MoqDemux {}

impl ElementImpl for MoqDemux {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Media over QUIC Demultiplexer",
                "Source/Network/QUIC",
                "Demultiplexes tracks/objects/groups for Media over QUIC",
                "Sanchayan Maity <sanchayan@asymptotic.io>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_pad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &gst::Caps::new_any(),
            )
            .unwrap();

            let audio_srcpad_template = gst::PadTemplate::new(
                "audio_%u",
                gst::PadDirection::Src,
                gst::PadPresence::Sometimes,
                &gst::Caps::new_any(),
            )
            .unwrap();

            let video_srcpad_template = gst::PadTemplate::new(
                "video_%u",
                gst::PadDirection::Src,
                gst::PadPresence::Sometimes,
                &gst::Caps::new_any(),
            )
            .unwrap();

            vec![
                sink_pad_template,
                audio_srcpad_template,
                video_srcpad_template,
            ]
        });

        PAD_TEMPLATES.as_ref()
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        if let gst::StateChange::ReadyToPaused = transition {
            let settings = self.settings.lock().unwrap();
            let track_namespace = settings.namespace.clone();
            drop(settings);

            match self.setup() {
                Ok((session, (reader, writer))) => {
                    let (tx_quit, rx_quit): (oneshot::Sender<()>, oneshot::Receiver<()>) =
                        oneshot::channel();

                    let (stream_close_tx, stream_close_rx): (Sender<u64>, Receiver<u64>) =
                        channel();

                    let self_ = self.ref_counted();
                    let ctrl_handler = Builder::new()
                        .name(CTRL_HANDLER_THREAD.to_string())
                        .spawn(move || {
                            self_.handle_ctrl_messages(reader, rx_quit);
                            gst::debug!(CAT, imp = self_, "Control handler thread exit");
                        })
                        .unwrap();

                    let self_ = self.ref_counted();
                    let stream_close_handler = Builder::new()
                        .name(STREAM_CLOSE_HANDLER_THREAD.to_string())
                        .spawn(move || {
                            self_.handle_stream_close(stream_close_rx);
                            gst::debug!(CAT, imp = self_, "Stream close handler thread exit");
                        })
                        .unwrap();

                    let mut state = self.state.lock().unwrap();
                    *state = State::Started(Started {
                        session,
                        writer,
                        ctrl_handler: Some(ctrl_handler),
                        thread_quit: Some(tx_quit),
                        pad_map: HashMap::new(),
                        track_map: HashMap::new(),
                        init_track_reader: InitTrackReader::new(track_namespace),
                        stream_close_handler: Some(stream_close_handler),
                        stream_close_tx: Some(stream_close_tx),
                    });

                    gst::info!(CAT, imp = self, "MoQ setup done");
                }
                Err(err) => {
                    gst::error!(CAT, imp = self, "MoQ setup failed: {err:?}");
                    return Err(gst::StateChangeError);
                }
            }
        }

        let ret = self.parent_change_state(transition)?;

        if transition == gst::StateChange::ReadyToNull {
            gst::info!(CAT, imp = self, "Stopping");

            let mut state = self.state.lock().unwrap();

            if let State::Started(ref mut state) = *state {
                if let Some(channel) = state.stream_close_tx.take() {
                    gst::debug!(
                        CAT,
                        imp = self,
                        "Signalling Stream close handler thread to exit"
                    );
                    drop(channel);
                }

                if let Some(handle) = state.stream_close_handler.take() {
                    gst::debug!(CAT, imp = self, "Joining stream close handler thread");
                    match handle.join() {
                        Ok(_) => gst::debug!(CAT, imp = self, "Joined stream close handler thread"),
                        Err(e) => {
                            gst::error!(
                                CAT,
                                imp = self,
                                "Failed to join stream close handler thread: {e:?}"
                            )
                        }
                    }
                }

                if let Some(channel) = state.thread_quit.take() {
                    gst::debug!(
                        CAT,
                        imp = self,
                        "Signalling Control message handler thread to exit"
                    );
                    let _ = channel.send(());
                }

                if let Some(handle) = state.ctrl_handler.take() {
                    gst::debug!(CAT, imp = self, "Joining control handler thread");
                    match handle.join() {
                        Ok(_) => gst::debug!(CAT, imp = self, "Joined control handler thread"),
                        Err(e) => {
                            gst::error!(
                                CAT,
                                imp = self,
                                "Failed to join control message handler thread: {e:?}"
                            )
                        }
                    }
                }

                gst::debug!(CAT, imp = self, "Closing MoQ session");
                state.writer.close();
                state
                    .session
                    .close(CONNECTION_CLOSE_CODE, CONNECTION_CLOSE_MSG.as_bytes());
            }

            gst::info!(CAT, imp = self, "Closed MoQ session");
        }

        Ok(ret)
    }
}

impl ObjectImpl for MoqDemux {
    fn constructed(&self) {
        self.parent_constructed();

        self.obj()
            .add_pad(&self.sinkpad)
            .expect("Failed to add sink pad");
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecUInt::builder("timeout")
                    .nick("Timeout")
                    .blurb("Value in seconds to timeout MoQ endpoint requests (0 = No timeout).")
                    .maximum(3600)
                    .default_value(DEFAULT_TIMEOUT)
                    .readwrite()
                    .build(),
                glib::ParamSpecString::builder("url")
                    .nick("MoQ URL to subscribe")
                    .blurb("MoQ URL to subscribe")
                    .build(),
                glib::ParamSpecString::builder("namespace")
                    .nick("Track namespace")
                    .blurb("MoQ Track namespace to subscribe")
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut settings = self.settings.lock().unwrap();

        match pspec.name() {
            "timeout" => {
                settings.timeout = value.get().expect("type checked upstream");
            }
            "url" => {
                let url = value.get::<String>().expect("type checked upstream");
                match Url::parse(&url) {
                    Ok(u) => {
                        let scheme = u.scheme().to_string();
                        if scheme != "https" && scheme != "moqt" {
                            gst::element_imp_error!(
                                self,
                                gst::ResourceError::Failed,
                                ["MoQ URL scheme must be https or moqt"]
                            );
                        }

                        settings.url = u;
                    }
                    Err(err) => {
                        gst::element_imp_error!(
                            self,
                            gst::ResourceError::Failed,
                            ["Failed to parse MoQ URL: {err:?}"]
                        );
                    }
                }
            }
            "namespace" => {
                settings.namespace = TrackNamespace::from_utf8_path(
                    value
                        .get::<String>()
                        .expect("type checked upstream")
                        .as_str(),
                );
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();

        match pspec.name() {
            "timeout" => settings.timeout.to_value(),
            "url" => settings.url.to_string().to_value(),
            "namespace" => settings.namespace.to_string().to_value(),
            _ => unimplemented!(),
        }
    }
}

#[glib::object_subclass]
impl ObjectSubclass for MoqDemux {
    const NAME: &'static str = "GstMoqDemux";
    type Type = super::MoqDemux;
    type ParentType = gst::Element;

    fn with_class(klass: &Self::Class) -> Self {
        let sinkpad = gst::Pad::builder_from_template(&klass.pad_template("sink").unwrap())
            .chain_function(|_pad, parent, buffer| {
                MoqDemux::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |demux| demux.sink_chain(buffer),
                )
            })
            .event_function(|pad, parent, event| {
                MoqDemux::catch_panic_pad_function(
                    parent,
                    || false,
                    |demux| demux.sink_event(pad, event),
                )
            })
            .build();

        Self {
            canceller: Mutex::new(utils::Canceller::default()),
            settings: Mutex::new(Settings::default()),
            state: Mutex::new(State::default()),
            sinkpad,
        }
    }
}

impl MoqDemux {
    fn open_session(&self, connection: QuinnConnection) -> Session {
        let settings = self.settings.lock().unwrap();
        let scheme = settings.url.scheme().to_string().clone();
        let url = settings.url.clone();
        drop(settings);

        let session = match scheme.as_str() {
            "https" => match connection {
                QuinnConnection::WebTransport(session) => session,
                QuinnConnection::Quic(_) => unreachable!(),
            },
            "moqt" => match connection {
                QuinnConnection::Quic(connection) => Session::raw(connection, url),
                QuinnConnection::WebTransport(_) => unreachable!(),
            },
            // We do not expect to be here as we verify the scheme
            // when setting the URL property.
            _ => unreachable!(),
        };

        session
    }

    async fn send_setup(&self, session: Session) -> Result<(Reader, Writer), gst::ErrorMessage> {
        match session.open_bi().await {
            Ok((s, r)) => {
                let mut writer = Writer::new(s);
                let mut reader = Reader::new(r);

                let versions: setup::Versions = [setup::Version::DRAFT_14].into();
                let client = setup::Client {
                    versions,
                    params: Default::default(),
                };

                match writer.encode(&client).await {
                    Ok(()) => {
                        gst::info!(CAT, imp = self, "Session client SETUP message send");
                    }
                    Err(err) => {
                        return Err(gst::error_msg!(
                            gst::ResourceError::Failed,
                            ["Failed to send Setup message: {err:?}"]
                        ));
                    }
                }

                gst::info!(CAT, imp = self, "Waiting for server SETUP message");

                match reader.decode::<setup::Server>().await {
                    Ok(Some(s)) => {
                        gst::info!(CAT, imp = self, "Session established: {s:?}");
                    }
                    Ok(None) => {
                        return Err(gst::error_msg!(
                            gst::ResourceError::Failed,
                            ["Failed to receive server setup message"]
                        ));
                    }
                    Err(err) => {
                        return Err(gst::error_msg!(
                            gst::ResourceError::Failed,
                            ["Failed to receive server setup message: {err:?}"]
                        ));
                    }
                }

                Ok((reader, writer))
            }
            Err(err) => Err(gst::error_msg!(
                gst::ResourceError::Failed,
                ["Control channel request failed: {err:?}"]
            )),
        }
    }

    async fn subscribe_catalog(
        &self,
        reader: &mut Reader,
        writer: &mut Writer,
        track_namespace: TrackNamespace,
    ) -> Result<(), gst::ErrorMessage> {
        let subscribe_msg: message::Message = message::Subscribe {
            id: CATALOG_SUBSCRIBE_ID,
            track_namespace,
            track_name: CATALOG_TRACK_NAME.to_string(),
            subscriber_priority: 0,
            group_order: message::GroupOrder::Ascending,
            forward: true,
            filter_type: message::FilterType::AbsoluteStart,
            start_location: Some(Location {
                group_id: 0,
                object_id: 0,
            }),
            end_group_id: None,
            params: Default::default(),
        }
        .into();

        match writer.encode(&subscribe_msg).await {
            Ok(()) => {
                gst::info!(
                    CAT,
                    imp = self,
                    "Catalog Subscribe message send {subscribe_msg:?}"
                );
            }
            Err(err) => {
                return Err(gst::error_msg!(
                    gst::ResourceError::Failed,
                    ["Failed to send Catalog Subscribe message: {err:?}"]
                ));
            }
        }

        match reader.decode::<message::Message>().await {
            Ok(Some(s)) => {
                gst::debug!(CAT, imp = self, "Catalog Subscribe response: {s:?}");
                match s {
                    message::Message::SubscribeOk(s) => {
                        gst::info!(CAT, imp = self, "Catalog SubscribeOk, {s:?}");
                    }
                    message::Message::SubscribeError(err) => {
                        return Err(gst::error_msg!(
                            gst::ResourceError::Failed,
                            ["Failed to Subscribe to Catalog: {err:?}"]
                        ));
                    }
                    m => {
                        gst::warning!(CAT, imp = self, "Catalog Unexpected response: {m:?}");
                        unimplemented!()
                    }
                }
            }
            Ok(None) => {
                return Err(gst::error_msg!(
                    gst::ResourceError::Failed,
                    ["Failed to Subscribe to Catalog"]
                ));
            }
            Err(err) => {
                return Err(gst::error_msg!(
                    gst::ResourceError::Failed,
                    ["Failed to Subscribe to Catalog: {err:?}"]
                ));
            }
        }

        Ok(())
    }

    // Request the QUIC connection or WebTransport session from upstream
    fn setup_shared_session(&self) -> Result<QuinnConnection, gst::ErrorMessage> {
        let sinkpad = self
            .obj()
            .static_pad("sink")
            .expect("Sink pad must be valid");

        gst::debug!(CAT, imp = self, "Requesting Quinn Connection Context");

        let mut q = gst::query::Context::new(QUINN_CONNECTION_CONTEXT);
        if sinkpad.peer_query(&mut q) {
            if let Some(ref mut context) = q.context_owned() {
                gst::debug!(CAT, imp = self, "Received Quinn Connection Context");

                self.obj().set_context(context);

                let s = context.structure();
                match s.get::<QuinnConnectionContext>("connection") {
                    Ok(context) => {
                        let c = context.0.connection.clone();
                        return Ok(c);
                    }
                    Err(err) => {
                        return Err(gst::error_msg!(
                            gst::ResourceError::Failed,
                            ["Context query failed, no Connection, {err:?}"]
                        ));
                    }
                }
            }

            Err(gst::error_msg!(
                gst::ResourceError::Failed,
                ["Connection context query failed, missing context"]
            ))
        } else {
            Err(gst::error_msg!(
                gst::ResourceError::Failed,
                ["Connection Context query failed"]
            ))
        }
    }

    fn setup_moq_session(&self, session: &Session) -> Result<(Reader, Writer), gst::ErrorMessage> {
        let settings = self.settings.lock().unwrap();
        let timeout = settings.timeout;
        drop(settings);

        match wait(&self.canceller, self.send_setup(session.clone()), timeout) {
            Ok(s) => match s {
                Ok(session) => Ok(session),
                Err(err) => Err(err),
            },
            Err(err) => match err {
                WaitError::FutureAborted => {
                    gst::warning!(CAT, imp = self, "Session setup aborted");
                    Err(gst::error_msg!(
                        gst::ResourceError::Failed,
                        ["Session setup aborted"]
                    ))
                }
                WaitError::FutureError(err) => Err(gst::error_msg!(
                    gst::ResourceError::Failed,
                    ["Session setup failed: {err:?}"]
                )),
            },
        }
    }

    fn setup_subscription(
        &self,
        reader: &mut Reader,
        writer: &mut Writer,
    ) -> Result<(), gst::ErrorMessage> {
        let settings = self.settings.lock().unwrap();
        let timeout = settings.timeout;
        let track_namespace = settings.namespace.clone();
        drop(settings);

        match wait(
            &self.canceller,
            self.subscribe_catalog(reader, writer, track_namespace),
            timeout,
        ) {
            Ok(s) => match s {
                Ok(session) => Ok(session),
                Err(err) => Err(err),
            },
            Err(err) => match err {
                WaitError::FutureAborted => {
                    gst::warning!(CAT, imp = self, "Session setup aborted");
                    Err(gst::error_msg!(
                        gst::ResourceError::Failed,
                        ["Session setup aborted"]
                    ))
                }
                WaitError::FutureError(err) => Err(gst::error_msg!(
                    gst::ResourceError::Failed,
                    ["Session setup failed: {err:?}"]
                )),
            },
        }
    }

    fn setup(&self) -> Result<(Session, (Reader, Writer)), gst::ErrorMessage> {
        let shared_session = self.setup_shared_session()?;
        let session = self.open_session(shared_session);
        let (mut reader, mut writer) = self.setup_moq_session(&session)?;
        self.setup_subscription(&mut reader, &mut writer)?;

        Ok((session, (reader, writer)))
    }

    fn handle_ctrl_messages(&self, mut reader: Reader, mut receiver: oneshot::Receiver<()>) {
        let ctrl_msg_handler = async {
            loop {
                tokio::select! {
                    biased;
                    quit = &mut receiver => match quit {
                        Ok(_) => break,
                        Err(e) => {
                                gst::error!(CAT, imp = self, "Error in oneshot channel {e:?}");
                                break;
                        },
                    },
                    res = reader.decode::<message::Message>() => match res {
                        Ok(Some(s)) => {
                            match s {
                                message::Message::PublishDone(s) => {
                                    gst::debug!(CAT, imp = self, "PublishDone {s:?}");

                                    let state = self.state.lock().unwrap();
                                    if let State::Started(ref state) = *state {
                                        if let Some(p) = state.pad_map.get(&s.id) {
                                            gst::info!(CAT, imp = self, "SubscribeDone for pad {}", p.name());
                                            self.obj().send_event(gst::event::Eos::new());
                                        }
                                    }
                                    drop(state);
                                }
                                message::Message::SubscribeOk(s) => {
                                    gst::info!(CAT, imp = self, "SubscribeOk {s:?}");
                                }
                                message::Message::SubscribeError(s) => {
                                    gst::element_imp_error!(
                                        self,
                                        gst::ResourceError::Failed,
                                        ["Subscribe error: {:?}", s.reason_phrase]
                                    );
                                }
                                m => {
                                    gst::warning!(CAT, imp = self, "Unhandled control message: {m:?}");
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            gst::error!(CAT, imp = self, "Error receiving control messages: {err:?}");
                            break;
                        }
                    },
                }
            }
        };

        RUNTIME.block_on(ctrl_msg_handler);

        gst::info!(CAT, imp = self, "Quit control message handler thread");
    }

    fn get_or_create_srcpad(
        &self,
        state: &mut Started,
        subscribe_id: u64,
        caps: gst::Caps,
    ) -> (bool, gst::Pad) {
        if let Some(pad) = state.pad_map.get(&subscribe_id) {
            return (false, pad.clone());
        }

        let s = caps.structure(0).unwrap();
        let is_video = s.name().contains("video");
        let pad_name = if is_video { "video_%u" } else { "audio_%u" };

        let templ = self.obj().element_class().pad_template(pad_name).unwrap();

        let stream_pad_name = if is_video {
            format!("video_{}", subscribe_id)
        } else {
            format!("audio_{}", subscribe_id)
        };

        let srcpad = gst::Pad::builder_from_template(&templ)
            .name(stream_pad_name.clone())
            .build();

        srcpad.set_active(true).unwrap();

        let stream_start_evt = gst::event::StreamStart::builder(&subscribe_id.to_string())
            .group_id(gst::GroupId::next())
            .build();
        srcpad.push_event(stream_start_evt);

        let segment_evt = gst::event::Segment::new(&gst::FormattedSegment::<gst::ClockTime>::new());
        srcpad.push_event(segment_evt);

        self.obj().add_pad(&srcpad).expect("Failed to add pad");

        gst::info!(
            CAT,
            imp = self,
            "Added pad {stream_pad_name} for stream id {subscribe_id}"
        );

        state.pad_map.insert(subscribe_id, srcpad.clone());

        (true, srcpad)
    }

    fn stream_sink_chain(
        &self,
        mut buffer: gst::Buffer,
        state: &mut Started,
        stream_id: u64,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        if let hash_map::Entry::Vacant(e) = state.track_map.entry(stream_id) {
            e.insert(TrackReader::new(stream_id));

            gst::trace!(
                CAT,
                imp = self,
                "Created new TrackReader for stream id: {stream_id}"
            );
        }

        if let Some(reader) = state.track_map.get_mut(&stream_id) {
            reader.push_buffer(&mut buffer)?;

            if reader.stream_header.is_none() || reader.subgroup_header.is_none() {
                // We could not even parse header with data so far,
                // just return
                return Ok(gst::FlowSuccess::Ok);
            }

            // Header is parsed, Subscribe ID should be valid
            let subscribe_id = reader.subscribe_id;

            gst::trace!(
                CAT,
                imp = self,
                "Stream id: {stream_id}, Subscribe id: {subscribe_id}"
            );

            if !state.init_track_reader.init_tracks_done() {
                gst::info!(CAT, imp = self, "Waiting to receive all init tracks");
                return Ok(gst::FlowSuccess::Ok);
            }

            if let Some(buffer) = reader.decode() {
                let caps = state.init_track_reader.get_caps_for_track(subscribe_id);
                let (pad_created, srcpad) = self.get_or_create_srcpad(state, subscribe_id, caps);

                gst::trace!(
                    CAT,
                    imp = self,
                    "Stream id: {stream_id}, Subscribe id: {subscribe_id}, pad_created: {pad_created}"
                );

                if pad_created {
                    // We created the pad for first time, send init track now
                    let init_track_buffer =
                        state.init_track_reader.get_init_track_buffer(subscribe_id);

                    gst::debug!(
                        CAT,
                        imp = self,
                        "Pad created, pushing init track buffer for subscribe id: {}",
                        subscribe_id
                    );

                    srcpad.push(init_track_buffer.clone())?;
                }

                gst::trace!(
                    CAT,
                    imp = self,
                    "Pushing buffer for subscribe id: {}",
                    subscribe_id
                );

                srcpad.push(buffer)?;
            }
        }

        Ok(gst::FlowSuccess::Ok)
    }

    fn sink_chain(&self, buffer: gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = self.state.lock().unwrap();

        if let State::Started(ref mut state) = *state {
            let meta = buffer.meta::<QuinnQuicMeta>();

            match meta {
                Some(m) => {
                    if m.is_datagram() {
                        gst::trace!(CAT, imp = self, "Got buffer on datagram, dropping...");
                    } else {
                        let stream_id = m.stream_id();
                        gst::trace!(CAT, imp = self, "Got buffer on stream: {stream_id}");
                        return self.stream_sink_chain(buffer, state, stream_id);
                    }
                }
                None => {
                    gst::warning!(CAT, imp = self, "Buffer dropped, no metadata");
                }
            }
        }

        Ok(gst::FlowSuccess::Ok)
    }

    fn sink_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
        use gst::EventView;

        gst::trace!(CAT, imp = self, "Handling event {:?}", event);

        if let EventView::CustomDownstream(ev) = event.view() {
            let Some(s) = ev.structure() else {
                gst::warning!(CAT, imp = self, "Missing Structure from {event:?}");
                return false;
            };

            if s.name() != QUIC_STREAM_CLOSE_CUSTOMDOWNSTREAM_EVENT {
                gst::warning!(CAT, imp = self, "Unexpected custom downstream event");
                return true;
            }

            let Ok(stream_id) = s.get::<u64>(QUIC_STREAM_ID) else {
                gst::warning!(CAT, imp = self, "Missing Stream ID");
                return false;
            };

            gst::trace!(CAT, imp = self, "Stream closed: {stream_id}");

            let mut state = self.state.lock().unwrap();
            if let State::Started(ref mut state) = *state {
                if let Some(stream_close_tx) = state.stream_close_tx.as_ref() {
                    let _ = stream_close_tx.send(stream_id);
                }
            }

            return true;
        }

        gst::Pad::event_default(pad, Some(&*self.obj()), event)
    }

    fn handle_stream_close(&self, stream_close_rx: Receiver<u64>) {
        loop {
            let Ok(stream_id) = stream_close_rx.recv() else {
                break;
            };

            let mut state = self.state.lock().unwrap();
            let State::Started(ref mut state) = *state else {
                continue;
            };

            gst::trace!(CAT, imp = self, "Handling close for Stream ID: {stream_id}");

            let Some(ref mut reader) = state.track_map.remove(&stream_id) else {
                gst::error!(
                    CAT,
                    imp = self,
                    "Missing TrackReader for Stream ID: {stream_id}"
                );
                continue;
            };

            let (Some(mut buffer), subscribe_id) = (reader.decode(), reader.subscribe_id) else {
                continue;
            };

            if !state.init_track_reader.init_tracks_done() {
                match state.init_track_reader.push(subscribe_id, &mut buffer) {
                    Ok(Some(subscribe_msgs)) => {
                        RUNTIME.block_on(async {
                            for subscribe_msg in subscribe_msgs {
                                if let Err(err) = state.writer.encode(&subscribe_msg).await {
                                    gst::element_imp_error!(
                                        self,
                                        gst::ResourceError::Failed,
                                        ["Failed to send init track request: {err:?}"]
                                    );
                                    continue;
                                }
                            }
                        });
                    }
                    Ok(None) => {
                        gst::trace!(
                            CAT,
                            imp = self,
                            "Pushing buffer for subscribe id: {}",
                            subscribe_id
                        );
                    }
                    Err(err) => {
                        gst::element_imp_error!(self, gst::ResourceError::Failed, ["{err:?}"]);
                    }
                }
            }

            if let Some(pad) = state.pad_map.get(&subscribe_id) {
                gst::trace!(
                    CAT,
                    imp = self,
                    "Pushing buffer for subscribe id: {}",
                    subscribe_id
                );

                if let Err(err) = pad.push(buffer) {
                    gst::warning!(CAT, imp = self, "Failed to push buffer: {err:?}");
                }
            }
        }

        gst::trace!(CAT, imp = self, "Stream close handler thread exit");
    }
}
