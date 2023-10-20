// GStreamer Icecast Sink
//
// Copyright (C) 2023 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
//
// Icecast protocol specification: https://gist.github.com/ePirat/adc3b8ba00d85b7e3870

/**
 * SECTION:element-icecastsink
 * @see_also: shout2send
 *
 * Sends an audio stream to an Icecast server.
 *
 * ## Example pipelines
 *
 * |[
 * gst-launch-1.0 uridecodebin3 uri=file:///path/to/audio.file ! audioconvert ! audioresample ! voaacenc ! icecastsink location='ice+http://source:password@rocketserver:8000/radio' 2>&1
 * ]| This will decode an audio file and re-encode it to AAC-LC and stream it to a local icecast server.
 *
 * |[
 * gst-launch-1.0 uridecodebin3 uri=sdp:///path/to/dante-avio.sdp ! queue ! audioconvert ! audioresample ! voaacenc ! icecastsink location='ice+http://source:password@rocketserver:8000/radio' 2>&1
 * ]| This will receive an AES67 audio stream specified in the SDP file from the local network, re-encode it to AAC-LC and stream it to a local icecast server.
 *
 * Since: plugins-rs-0.14.0
 */
use atomic_refcell::AtomicRefCell;

use data_encoding::BASE64;

use std::sync::{LazyLock, Mutex};

use futures::future;
use futures::prelude::*;

use httparse::Response;

use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::runtime;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Duration;

use url::Url;

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_base::subclass::prelude::*;

use crate::icecastsink::utils;

const DEFAULT_LOCATION: Option<Url> = None;
const DEFAULT_TIMEOUT: u32 = 10_000; // in millisecs
const DEFAULT_PUBLIC: bool = true;
const DEFAULT_STREAM_NAME: Option<String> = None;

// Hardcoded for now
const USER_AGENT: &str = concat!(
    "GStreamer icecastsink ",
    env!("CARGO_PKG_VERSION"),
    "-",
    env!("COMMIT_ID")
);

#[derive(Debug, Clone)]
struct Settings {
    location: Option<Url>,
    timeout: u32, // millisecs
    public: bool,
    stream_name: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            location: DEFAULT_LOCATION,
            timeout: DEFAULT_TIMEOUT,
            public: DEFAULT_PUBLIC,
            stream_name: DEFAULT_STREAM_NAME,
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Default)]
enum State {
    #[default]
    // Nothing happening yet
    Stopped,
    // Initiated TCP connection to server
    Connecting {
        join_handle: JoinHandle<Result<tokio::net::TcpStream, gst::ErrorMessage>>,
    },
    // Streaming thread is waiting for connection + initial handshakes to complete
    WaitingForConnect,
    // Streaming data
    Streaming {
        stream: tokio::net::TcpStream,
    },
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AudioInfo {
    pub(crate) rate: i32,
    pub(crate) channels: i32,
}

// Streamheaders are unused for now but will come in handy if we implement reconnecting
// (or we could just drop them from the struct and assume they'll always be in the caps
// which is what we do currently anyway)
#[derive(Clone, Debug, Default, PartialEq)]
enum MediaFormat {
    #[default]
    None,
    Mpeg1Audio(AudioInfo),
    AacAudio(AudioInfo),
    FlacAudio(AudioInfo, Vec<gst::Buffer>),
    OggAudio(AudioInfo, &'static str, Vec<gst::Buffer>),
}

#[derive(Debug, Default)]
pub struct IcecastSink {
    settings: Mutex<Settings>,
    state: AtomicRefCell<State>,
    canceller: Mutex<Option<future::AbortHandle>>,
    media_format: Mutex<MediaFormat>,
    caps_tx: AtomicRefCell<Option<oneshot::Sender<()>>>,
}

pub(crate) static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "icecastsink",
        gst::DebugColorFlags::empty(),
        Some("Icecast sink"),
    )
});

static RUNTIME: LazyLock<runtime::Runtime> = LazyLock::new(|| {
    runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(1)
        .build()
        .unwrap()
});

impl MediaFormat {
    fn content_type(&self) -> Option<String> {
        let content_type = match self {
            MediaFormat::None => return None,
            MediaFormat::Mpeg1Audio(..) => "audio/mpeg".to_string(),
            MediaFormat::AacAudio(..) => "audio/aac".to_string(),
            MediaFormat::FlacAudio(..) => "audio/flac".to_string(),
            // rsas 1.3 only seems to works with plain audio/ogg type, needs more investigation
            // and testing, also with other servers.
            // MediaFormat::OggAudio(_, codec_name, ..) => format!("audio/ogg; codecs={codec_name}"),
            MediaFormat::OggAudio(_, _codec_name, ..) => "audio/ogg".to_string(),
        };
        Some(content_type)
    }
    fn ice_audio_info(&self) -> Option<String> {
        match self {
            MediaFormat::None => None,
            MediaFormat::Mpeg1Audio(ref audio_info)
            | MediaFormat::AacAudio(ref audio_info)
            | MediaFormat::FlacAudio(ref audio_info, ..)
            | MediaFormat::OggAudio(ref audio_info, ..) => Some(format!(
                "channels={};samplerate={}",
                audio_info.channels, audio_info.rate
            )),
        }
    }
}

impl IcecastSink {
    fn set_location(&self, uri: Option<&str>) -> Result<(), glib::Error> {
        if self.obj().current_state() != gst::State::Null {
            return Err(glib::Error::new(
                gst::URIError::BadState,
                "Changing the `location` property on a started `icecastsink` is not supported",
            ));
        }

        let mut settings = self.settings.lock().unwrap();

        let Some(uri) = uri else {
            settings.location = DEFAULT_LOCATION;
            return Ok(());
        };

        let uri = Url::parse(uri).map_err(|err| {
            glib::Error::new(
                gst::URIError::BadUri,
                &format!("Failed to parse URI '{uri}': {err:?}"),
            )
        })?;

        if uri.scheme() != "ice+http" {
            return Err(glib::Error::new(
                gst::URIError::UnsupportedProtocol,
                &format!("Unsupported URI scheme '{}'", uri.scheme()),
            ));
        }

        settings.location = Some(uri);

        Ok(())
    }
}

impl ObjectImpl for IcecastSink {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("location")
                    .nick("Location")
                    .blurb("Icecast server, credentials and mount path, e.g. ice+http://source:p4ssw0rd@ingest.smoothjazz.radio:8000/radio")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("timeout")
                    .nick("Timeout")
                    .blurb("Timeout for network activity, in milliseconds")
                    .maximum(60_000)
                    .default_value(DEFAULT_TIMEOUT)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("public")
                    .nick("Public")
                    .blurb("Whether the stream should be listed on the server's stream directory")
                    .default_value(DEFAULT_PUBLIC)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("stream-name")
                    .nick("Stream Name")
                    .blurb("Name of the stream (if not configured server-side for the mount point)")
                    .mutable_ready()
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }
    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let res = match pspec.name() {
            "location" => {
                let location = value.get::<Option<&str>>().expect("type checked upstream");
                self.set_location(location)
            }
            "timeout" => {
                let mut settings = self.settings.lock().unwrap();
                let timeout = value.get().expect("type checked upstream");
                settings.timeout = timeout;
                Ok(())
            }
            "public" => {
                let mut settings = self.settings.lock().unwrap();
                let public = value.get().expect("type checked upstream");
                settings.public = public;
                Ok(())
            }
            "stream-name" => {
                let mut settings = self.settings.lock().unwrap();
                settings.stream_name = value
                    .get::<Option<String>>()
                    .expect("type checked upstream");
                Ok(())
            }
            name => unimplemented!("Property '{name}'"),
        };

        if let Err(err) = res {
            gst::error!(
                CAT,
                imp = self,
                "Failed to set property `{}`: {:?}",
                pspec.name(),
                err
            );
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "location" => {
                let settings = self.settings.lock().unwrap();
                let location = settings.location.as_ref().map(Url::to_string);

                location.to_value()
            }
            "timeout" => {
                let settings = self.settings.lock().unwrap();
                settings.timeout.to_value()
            }
            "public" => {
                let settings = self.settings.lock().unwrap();
                settings.public.to_value()
            }
            "stream-name" => {
                let settings = self.settings.lock().unwrap();
                settings.stream_name.to_value()
            }
            name => unimplemented!("Property '{name}'"),
        }
    }
}

impl GstObjectImpl for IcecastSink {}

impl ElementImpl for IcecastSink {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Icecast Sink",
                "Sink/Network",
                "Sends an audio stream to an Icecast server",
                "Tim-Philipp Müller <tim centricular com>",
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
                &[
                    // MP3/MP2/MP1 audio
                    gst::Structure::builder("audio/mpeg")
                        .field("mpegversion", 1)
                        .field("layer", gst::IntRange::new(1, 3))
                        .field("channels", gst::IntRange::new(1, 2))
                        .field(
                            "rate",
                            gst::List::new([
                                8000i32, 11025, 12000, 16000, 22050, 24000, 32000, 44100,
                                48000, // CHECK
                            ]),
                        )
                        .field("parsed", true)
                        .build(),
                    // AAC / ADTS
                    gst::Structure::builder("audio/mpeg")
                        .field("mpegversion", gst::List::new([2i32, 4]))
                        .field(
                            "rate",
                            gst::List::new([48000i32, 96000, 44100, 22050, 11025]),
                        )
                        .field("stream-format", "adts")
                        .field("framed", true)
                        .build(),
                    // FLAC - encoder might not set the framed field, add a flacparse if in doubt
                    // (it's the only way to ensure we're getting proper timestamps on the input)
                    gst::Structure::builder("audio/x-flac")
                        .field("channels", gst::IntRange::new(1, 2))
                        .field(
                            "rate",
                            gst::List::new([48000i32, 96000, 44100, 22050, 11025]),
                        )
                        .field("framed", true)
                        .build(),
                    // Ogg Audio
                    gst::Structure::builder("audio/ogg").build(),
                ]
                .into_iter()
                .collect::<gst::Caps>(),
            )
            .unwrap();

            vec![sink_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

impl BaseSinkImpl for IcecastSink {
    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let settings = self.settings.lock().unwrap();

        let Some(url) = settings.location.as_ref() else {
            return Err(gst::error_msg!(
                gst::ResourceError::Settings,
                ["No location set"]
            ));
        };

        gst::info!(
            CAT,
            imp = self,
            "Location: {url}",
        );

        gst::info!(
            CAT,
            imp = self,
            "Initiating connection to server (in new thread).. "
        );

        let mut state = self.state.borrow_mut();
        *state = self.initiate_server_connect(
            url.clone(),
            settings.public,
            settings.stream_name.clone(),
        )?;

        gst::info!(CAT, imp = self, "Started");

        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = self.state.borrow_mut();
        *state = State::Stopped;

        let mut format_storage = self.media_format.lock().unwrap();
        *format_storage = MediaFormat::None;

        let canceller = self.canceller.lock().unwrap();
        assert!(canceller.is_none());

        gst::info!(CAT, imp = self, "Stopped");

        Ok(())
    }

    fn unlock(&self) -> Result<(), gst::ErrorMessage> {
        gst::debug!(CAT, imp = self, "Unlocking");

        let canceller = self.canceller.lock().unwrap();
        if let Some(ref canceller) = *canceller {
            gst::debug!(CAT, imp = self, "Signalling abort to canceller");
            canceller.abort();
            // Canceller will be cleared out when the waiter wakes up
        }
        Ok(())
    }

    fn set_caps(&self, caps: &gst::Caps) -> Result<(), gst::LoggableError> {
        gst::info!(CAT, imp = self, "Got caps {}", caps);

        let s = caps.structure(0).unwrap();

        let media_format = match s.name().as_str() {
            "audio/mpeg" => {
                let rate = s.get::<i32>("rate").unwrap();
                let channels = s.get::<i32>("channels").unwrap();
                let mpegversion = s.get::<i32>("mpegversion").unwrap();

                let audio_info = AudioInfo { rate, channels };

                match mpegversion {
                    1 => MediaFormat::Mpeg1Audio(audio_info),
                    2 | 4 => MediaFormat::AacAudio(audio_info),
                    _ => unreachable!(),
                }
            }
            "audio/x-flac" => {
                let rate = s.get::<i32>("rate").unwrap();
                let channels = s.get::<i32>("channels").unwrap();
                let audio_info = AudioInfo { rate, channels };

                // Technically this is optional and we could pick the headers up in-band, but
                // for now require stream headers for simplicity, as they will be useful when
                // trying to implement reconnecting later.
                let streamheaders = utils::get_streamheaders_from_caps(s)?;

                MediaFormat::FlacAudio(audio_info, streamheaders)
            }
            "audio/ogg" => {
                let streamheaders = utils::get_streamheaders_from_caps(s)?;

                let (codec_name, audio_info) = utils::parse_ogg_audio_streamheaders(&streamheaders)
                    .map_err(|error_string| gst::loggable_error!(CAT, "{}", error_string))?;

                MediaFormat::OggAudio(audio_info, codec_name, streamheaders)
            }
            media_type => {
                unreachable!("Caps with unexpected media type {media_type}");
            }
        };

        gst::info!(CAT, imp = self, "{media_format:?}");

        let mut caps_tx_storage = self.caps_tx.borrow_mut();
        let mut temp = None;
        std::mem::swap(&mut *caps_tx_storage, &mut temp);
        if let Some(caps_tx) = temp {
            let _ = caps_tx.send(());
        }

        let mut format_storage = self.media_format.lock().unwrap();
        *format_storage = media_format;

        Ok(())
    }

    // Do the initial connect wait in prepare so it's done before the first buffer gets synced
    fn prepare(&self, _buffer: &gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = self.state.borrow_mut();

        if !matches!(*state, State::Connecting { .. }) {
            return Ok(gst::FlowSuccess::Ok);
        }

        let mut temp = State::WaitingForConnect;
        std::mem::swap(&mut *state, &mut temp);
        let State::Connecting { join_handle } = temp else {
            unreachable!()
        };

        gst::info!(CAT, imp = self, "Waiting for connection + handshake to server to complete");

        let future = async {
            // Join failures can happen if the async task panics
            join_handle
                .await
                .map_err(|err| gst::error_msg!(gst::LibraryError::Failed, ["{err}"]))?
        };

        let res = self.wait(future);

        let stream = match res {
            Ok(res) => res,
            Err(Some(err)) => {
                gst::info!(CAT, imp = self, "Error {err:?}");
                *state = State::Error;
                self.post_error_message(err);
                return Err(gst::FlowError::Error);
            }
            Err(None) => {
                gst::debug!(CAT, imp = self, "Flushing");
                *state = State::Error;
                return Err(gst::FlowError::Flushing);
            }
        };

        *state = State::Streaming { stream };
        gst::info!(CAT, imp = self, "Ready to stream");

        Ok(gst::FlowSuccess::Ok)
    }

    fn render(&self, buffer: &gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = self.state.borrow_mut();

        match *state {
            // FIXME: move this into functions on IcecastSink itself
            State::Streaming { ref mut stream } => {
                let map = buffer.map_readable().map_err(|_| {
                    gst::error_msg!(gst::CoreError::Failed, ["Failed to map buffer"]);
                    gst::FlowError::Error
                })?;
                let write_data = map.as_slice();

                gst::log!(CAT, imp = self, "Sending {buffer:?}..");

                let future = async move {
                    stream.write_all(write_data).await.map_err(|err| {
                        gst::error_msg!(
                            gst::ResourceError::Write,
                            ["Failed to send data to server - {:?}", err]
                        )
                    })
                };

                let res = self.wait(future);

                gst::log!(CAT, imp = self, "Done sending buffer: {res:?}");

                match res {
                    Ok(res) => res,
                    Err(Some(err)) => {
                        gst::info!(CAT, imp = self, "Error {:?}", err);
                        *state = State::Error;
                        self.post_error_message(err);
                        return Err(gst::FlowError::Error);
                    }
                    Err(None) => {
                        gst::debug!(CAT, imp = self, "Flushing");
                        *state = State::Error;
                        return Err(gst::FlowError::Flushing);
                    }
                };
            }
            State::Error => return Err(gst::FlowError::Error),
            _ => unreachable!("state: {state:?}"),
        }

        Ok(gst::FlowSuccess::Ok)
    }
}

impl URIHandlerImpl for IcecastSink {
    const URI_TYPE: gst::URIType = gst::URIType::Sink;

    fn protocols() -> &'static [&'static str] {
        &["ice+http"] // TODO: add "ice+https"
    }

    fn uri(&self) -> Option<String> {
        let settings = self.settings.lock().unwrap();

        settings.location.as_ref().map(Url::to_string)
    }

    fn set_uri(&self, uri: &str) -> Result<(), glib::Error> {
        self.set_location(Some(uri))
    }
}

impl IcecastSink {
    fn wait<F, T>(&self, future: F) -> Result<T, Option<gst::ErrorMessage>>
    where
        F: Send + Future<Output = Result<T, gst::ErrorMessage>>,
        T: Send + 'static,
    {
        let timeout = self.settings.lock().unwrap().timeout;

        let mut canceller = self.canceller.lock().unwrap();
        let (abort_handle, abort_registration) = future::AbortHandle::new_pair();
        canceller.replace(abort_handle);
        drop(canceller);

        // Wrap in a timeout
        let future = async {
            if timeout == 0 {
                future.await
            } else {
                let res = tokio::time::timeout(Duration::from_millis(timeout.into()), future).await;

                match res {
                    Ok(res) => res,
                    Err(_) => Err(gst::error_msg!(
                        gst::ResourceError::Write,
                        ["Request timeout"]
                    )),
                }
            }
        };

        // And make abortable
        let future = async {
            match future::Abortable::new(future, abort_registration).await {
                Ok(res) => res.map_err(Some),
                Err(_) => Err(None),
            }
        };

        let res = {
            let _enter = RUNTIME.enter();
            futures::executor::block_on(future)
        };

        /* Clear out the canceller */
        let _ = self.canceller.lock().unwrap().take();

        res
    }

    fn initiate_server_connect(
        &self,
        url: Url,
        public: bool,
        stream_name: Option<String>,
    ) -> Result<State, gst::ErrorMessage> {
        let self_clone = self.to_owned();

        let (caps_tx, caps_rx) = oneshot::channel();

        let mut caps_tx_storage = self.caps_tx.borrow_mut();
        *caps_tx_storage = Some(caps_tx);

        let join_handle = RUNTIME.spawn(async move {
            let sink = self_clone;

            let public = public as i32;

            let host_name = url.host_str().unwrap();
            let port = url.port().unwrap_or(8000);
            let path = url.path();
            let username = url.username();
            let password = url.password().unwrap_or("");

            gst::info!(CAT, imp = sink, "Connecting to server {host_name}:{port}..");

            let stream = TcpStream::connect(format!("{host_name}:{port}"))
                .await
                .map_err(|err| {
                    gst::error_msg!(
                        gst::ResourceError::OpenWrite,
                        ["Failed to connect to server {host_name}:{port} - {:?}", err]
                    )
                })?;

            gst::info!(CAT, imp = sink, "Connected to server {host_name}:{port}");

            let options_request = format!(
                "\
                OPTIONS * HTTP/1.1\r\n\
                Host: {host_name}:{port}\r\n\
                User-Agent: {USER_AGENT}\r\n\
                Connection: keep-alive\r\n\
                \r\n"
            );

            let mut stream = BufReader::new(stream);

            gst::info!(CAT, imp = sink, "Sending OPTIONS request to server..");

            stream
                .write_all(options_request.as_bytes())
                .await
                .map_err(|err| {
                    gst::error_msg!(
                        gst::ResourceError::OpenWrite,
                        ["Failed to send OPTIONS request to server - {:?}", err]
                    )
                })?;

            let mut response = String::new();

            // This uses String which assumes the response (and any data that follows) is UTF-8,
            // which is a reasonable assumption in our case. In the unlikely case that it's not
            // the task will panic and the panic will be caught gracefully when joining later.
            while !response.ends_with("\r\n\r\n") {
                stream.read_line(&mut response).await.map_err(|err| {
                    gst::error_msg!(
                        gst::ResourceError::OpenWrite,
                        [
                            "Failed to complete OPTIONS handshake with server - {:?}",
                            err
                        ]
                    )
                })?;
            }

            // Server quirk/bug: sends bogus \r\n in middle of response headers (rsas 1.0.3)
            // We get an extra stanza after the first \r\n\r\n, fold that into the original response.
            // Headers are technically case-insensitive, but we're dealing with a specific server here.
            if response.contains("Server: rocketstreamingserver")
                && !response.contains("Content-Length: ")
                && stream.buffer().ends_with(b"\r\n\r\n")
            {
                response.pop().unwrap();
                response.pop().unwrap();
                while !response.ends_with("\r\n\r\n") {
                    stream.read_line(&mut response).await.map_err(|err| {
                        gst::error_msg!(
                            gst::ResourceError::OpenWrite,
                            [
                                "Failed to complete OPTIONS handshake with server - {:?}",
                                err
                            ]
                        )
                    })?;
                }
            }

            gst::info!(CAT, imp = sink, "OPTIONS response: {response}");

            // Parse OPTIONS response
            let mut r_headers = [httparse::EMPTY_HEADER; 32];
            let mut r = Response::new(&mut r_headers);

            use httparse::Status::{Complete, Partial};

            match r.parse(response.as_bytes()) {
                Ok(Complete(_)) => {
                    gst::trace!(CAT, imp = sink, "Parsed OPTIONS response: {r:?}");

                    match r.code {
                        // 200-204 - success
                        Some(200..=204) => Ok(()),
                        // 401 - Authentication required - ignore, we'll just authenticate the PUT
                        Some(401) => Ok(()),
                        // 405 - Method Not Allowed - not promising, but ignore for now
                        Some(405) => Ok(()),
                        // Everything else is unexpected
                        _ => Err(gst::error_msg!(
                            gst::ResourceError::OpenWrite,
                            [
                                "Error probing server via OPTIONS request: {} {}",
                                r.code.unwrap(),
                                r.reason.unwrap_or("")
                            ]
                        )),
                    }
                }
                Ok(Partial) => Err(gst::error_msg!(
                    gst::ResourceError::OpenWrite,
                    ["Failed to parse OPTIONS response from server: partial response"]
                )),
                Err(err) => Err(gst::error_msg!(
                    gst::ResourceError::OpenWrite,
                    ["Failed to parse OPTIONS response from server: {err:?}"]
                )),
            }?;

            // There should be no content body in the response, but better be safe
            if let Some(mut content_len) = r.headers.iter()
                .find(|h| h.name.eq_ignore_ascii_case("content-length"))
                .and_then(|h| std::str::from_utf8(h.value).ok())
                .and_then(|s| s.parse::<usize>().ok()) {
                gst::debug!(CAT, imp = sink, "Content-Length: {content_len} bytes");
                while content_len > 0 {
                    let n_bytes = content_len.min(4096);
                    gst::trace!(CAT, imp = sink, "Reading {n_bytes} content bytes");
                    let mut buf = vec![0u8; n_bytes];
                    let _ = stream.read_exact(&mut buf).await.map_err(|err| {
                        gst::error_msg!(
                            gst::ResourceError::OpenWrite,
                            ["Failed to read content after OPTIONS response - {:?}", err]
                        )
                    })?;
                    content_len -= n_bytes;
                }
            }

            //  Discard any remaining bytes in the read buffer
            if !stream.buffer().is_empty() {
                let n_bytes = stream.buffer().len();
                gst::warning!(CAT, imp = sink, "Discarding {n_bytes} excess bytes after OPTIONS response!");
                let mut buf = vec![0u8; n_bytes];
                let _ = stream.read_exact(&mut buf).await.unwrap();
            }

            // Wait for initial caps to come through (errors will be handled below)
            gst::info!(CAT, imp = sink, "Waiting for initial caps..");

            let _ = caps_rx.await;

            let (content_type, ice_audio_info) = {
                let media_format_guard = sink.media_format.lock().unwrap();
                if *media_format_guard == MediaFormat::None {
                    return Err(gst::error_msg!(
                        gst::StreamError::Format,
                        ["No media format configured"]
                    ));
                }

                gst::info!(CAT, imp = sink, "Media format: {media_format_guard:?}");
                let content_type = media_format_guard.content_type().unwrap();

                // TODO: doesn't include e.g. bitrate=128
                let ice_audio_info = media_format_guard.ice_audio_info().unwrap();

                (content_type, ice_audio_info)
            };

            let auth_header = if !username.is_empty() || !password.is_empty() {
                format!(
                    "Authorization: Basic {}",
                    BASE64.encode(format!("{username}:{password}").as_bytes())
                )
            } else {
                String::new()
            };

            let mut ice_headers = String::with_capacity(1024);
            ice_headers.push_str(&format!("Ice-audio-info: {ice_audio_info}\r\n"));
            ice_headers.push_str(&format!("Ice-public: {public}\r\n"));
            if let Some(stream_name) = stream_name {
                ice_headers.push_str(&format!("Ice-name: {stream_name}\r\n"));
            }

            let put_request = format!(
                "\
                PUT {path} HTTP/1.1\r\n\
                Host: {host_name}:{port}\r\n\
                {auth_header}\r\n\
                User-Agent: {USER_AGENT}\r\n\
                Content-Type: {content_type}\r\n\
                {ice_headers}\
                Expect: 100-continue\r\n\
                \r\n"
            );
            gst::info!(CAT, imp = sink, "PUT request: {put_request}");

            stream
                .write_all(put_request.as_bytes())
                .await
                .map_err(|err| {
                    gst::error_msg!(
                        gst::ResourceError::OpenWrite,
                        ["Failed to send PUT request to server - {:?}", err]
                    )
                })?;

            response.clear();
            while !response.ends_with("\r\n\r\n") {
                stream.read_line(&mut response).await.map_err(|err| {
                    gst::error_msg!(
                        gst::ResourceError::OpenWrite,
                        ["Failed to receive PUT request response - {:?}", err]
                    )
                })?;
            }

            gst::info!(CAT, imp = sink, "PUT response: {response}");

            // Parse PUT response
            let mut r_headers = [httparse::EMPTY_HEADER; 32];
            let mut r = Response::new(&mut r_headers);

            match r.parse(response.as_bytes()) {
                Ok(Complete(_)) => {
                    gst::trace!(CAT, imp = sink, "Parsed PUT response: {r:?}");

                    match r.code {
                        // 100-continue is what we're expecting
                        Some(100) => Ok(()),
                        // 200-204 - success - not what we were expecting, but good enough
                        Some(200..=204) => Ok(()),
                        // 401 - Authentication required
                        Some(401) => Err(gst::error_msg!(
                            gst::ResourceError::NotAuthorized,
                            ["Server didn't accept credentials for mount point {path}"]
                        )),
                        // 403 - Forbidden / Content Type Not Supported
                        Some(403) => match r.reason {
                            Some("Content-type not supported") => Err(gst::error_msg!(
                                gst::ResourceError::Settings,
                                ["Server doesn't support content type {content_type}"]
                            )),
                            Some("Mountpoint in use") => Err(gst::error_msg!(
                                gst::ResourceError::Busy,
                                ["Mount point {path} already in use by another client"]
                            )),
                            _ => Err(gst::error_msg!(
                                gst::ResourceError::Settings,
                                ["Server didn't accept content type {content_type} on mount point {path} ({})", r.reason.unwrap_or("no reason")]
                            )),
                        }
                        // 404 - Not Found
                        Some(404) => Err(gst::error_msg!(
                            gst::ResourceError::NotFound,
                            ["Server didn't accept mount point {path} ({})", r.reason.unwrap_or("no reason")]
                        )),
                        // 405 - Method Not Allowed
                        Some(405) => Err(gst::error_msg!(
                            gst::ResourceError::OpenWrite,
                            ["Server doesn't support PUT method, upgrade your server!"]
                        )),
                        // Everything else is unexpected
                        _ => Err(gst::error_msg!(
                            gst::ResourceError::OpenWrite,
                            [
                                "Error sending PUT request: {} {}",
                                r.code.unwrap(),
                                r.reason.unwrap_or("")
                            ]
                        )),
                    }
                }
                Ok(Partial) => Err(gst::error_msg!(
                    gst::ResourceError::OpenWrite,
                    ["Failed to parse PUT response from server: partial response"]
                )),
                Err(err) => Err(gst::error_msg!(
                    gst::ResourceError::OpenWrite,
                    ["Failed to parse PUT response from server: {err:?}"]
                )),
            }?;

            Ok(stream.into_inner()) // Return TcpStream
        });

        Ok(State::Connecting { join_handle })
    }
}

#[glib::object_subclass]
impl ObjectSubclass for IcecastSink {
    const NAME: &'static str = "GstIcecastSink";
    type Type = super::IcecastSink;
    type ParentType = gst_base::BaseSink;
    type Interfaces = (gst::URIHandler,);
}
