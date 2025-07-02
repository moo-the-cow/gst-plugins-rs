// Copyright (C) 2025, Sanchayan Maity <sanchayan@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

// Implements a track/object/group muxer as per the following specification
// https://datatracker.ietf.org/doc/draft-ietf-moq-transport/
//
// QUIC connection or WebTransport session will be shared with `quinnquicsink`
// or `quinnwtserversink` downstream. MoQ Control messages require a
// bi-directional stream. This bi-directional stream is the Control channel
// and all Control messages are exchanged on this stream. This bi-directional
// stream & all control messages are handled here.
//
// Actual media is always send on a uni-directional stream by the MoQ relay
// which is handled by either the QUIC or WebTransport element downstream.
//
// For setup the track namespace needs to be published in MoQ speak, media
// will always be send on uni-directional stream by the sink downstream.
// Data send by the sink is muxed into MoQ tracks based on subscribe IDs.
//
// This multiplexer is not a multiplexer in the traditional sense like other
// container muxers but forwards the media to MoQ relay via tracks, groups or
// objects downstream.

use crate::quinnconnection::*;
use crate::quinnquicmeta::QuinnQuicMeta;
use crate::quinnquicquery::*;
use crate::reader::Reader;
use crate::utils::{wait, WaitError, CONNECTION_CLOSE_CODE, CONNECTION_CLOSE_MSG, RUNTIME};
use crate::writer::Writer;
use crate::{common::*, utils};

use bytes::{Buf, Bytes, BytesMut};
use gst::{glib, prelude::*, subclass::prelude::*};
use moq_transport::data::{
    Datagram, ObjectStatus, StreamHeader, StreamHeaderType, SubgroupHeader, SubgroupObject,
    SubgroupObjectExt,
};
use moq_transport::{coding::*, message, setup};
use std::collections::HashMap;
use std::io::{self, Cursor, Read};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::atomic::AtomicU32,
    sync::atomic::AtomicU64,
    sync::atomic::Ordering,
    sync::Arc,
    sync::LazyLock,
    sync::Mutex,
    thread::{spawn, Builder, JoinHandle},
};
use tokio::sync::oneshot;
use url::Url;
use web_transport_quinn::Session;

static CTRL_HANDLER_THREAD: &str = "ctrl-msg-handler";
static CATALOG_TRACK: &str = ".catalog";
static INIT_TRACK_ID: u64 = 0;
static DEFAULT_PUBLISHER_PRIORITY: u8 = 0;
static DEFAULT_FRAGMENT_DURATION: u64 = 2000;
static DEFAULT_CHUNK_DURATION: u64 = i64::MAX as u64;

// Below defaults are for testing with moq-rs-ietf.
static DEFAULT_MOQ_TRACK_NAMESPACE: &str = "bbb";
static DEFAULT_MOQ_RELAY_ADDR: &str = "127.0.0.1";
static DEFAULT_MOQ_RELAY_PORT: u16 = 4443;
static DEFAULT_MOQ_SCHEME: &str = "moqt";

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "moqmux",
        gst::DebugColorFlags::empty(),
        Some("Media over QUIC Muxer"),
    )
});

#[derive(Default, Clone)]
struct MoqMuxSinkPadSettings {
    track_name: Option<String>,
    priority: Option<u8>,
}

impl From<gst::Structure> for MoqMuxSinkPadSettings {
    fn from(s: gst::Structure) -> Self {
        MoqMuxSinkPadSettings {
            track_name: s.get_optional::<String>("track-name").unwrap(),
            priority: s.get_optional::<u8>("priority").unwrap(),
        }
    }
}

impl From<MoqMuxSinkPadSettings> for gst::Structure {
    fn from(obj: MoqMuxSinkPadSettings) -> Self {
        gst::Structure::builder("track-settings")
            .field_if_some("track-name", obj.track_name)
            .field_if_some("priority", obj.priority)
            .build()
    }
}

#[derive(Default)]
pub(crate) struct MoqMuxSinkPad {
    settings: Mutex<MoqMuxSinkPadSettings>,
}

#[glib::object_subclass]
impl ObjectSubclass for MoqMuxSinkPad {
    const NAME: &'static str = "MoqMuxSinkPad";
    type Type = super::MoqMuxSinkPad;
    type ParentType = gst::GhostPad;
}

impl ObjectImpl for MoqMuxSinkPad {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecBoxed::builder::<gst::Structure>("track-settings")
                    .nick("Track Settings")
                    .blurb("MoQ track settings")
                    .mutable_ready()
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "track-settings" => {
                let s = value
                    .get::<gst::Structure>()
                    .expect("Must be a valid structure");
                let mut settings = self.settings.lock().unwrap();
                *settings = s.into();
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = self.settings.lock().unwrap();

        match pspec.name() {
            "track-settings" => Into::<gst::Structure>::into(settings.clone()).to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for MoqMuxSinkPad {}

impl PadImpl for MoqMuxSinkPad {}

impl ProxyPadImpl for MoqMuxSinkPad {}

impl GhostPadImpl for MoqMuxSinkPad {}

struct Started {
    session: Session,
    writer: Writer,
    ctrl_handler: Option<JoinHandle<()>>,
    thread_quit: Option<oneshot::Sender<()>>,
    // Track name -> Subscriber ID
    subscriber_ids: HashMap<String, u64>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Default)]
enum State {
    #[default]
    Stopped,
    Started(Started),
}

#[derive(Debug, Clone)]
struct Settings {
    timeout: u32,
    namespace: TrackNamespace,
    url: Url,
    fragment_duration: u64,
    chunk_duration: u64,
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

        Self {
            timeout: DEFAULT_TIMEOUT,
            namespace: TrackNamespace::from_utf8_path(DEFAULT_MOQ_TRACK_NAMESPACE),
            url: relay_url,
            fragment_duration: DEFAULT_FRAGMENT_DURATION,
            chunk_duration: DEFAULT_CHUNK_DURATION,
        }
    }
}

struct TrackData {
    init_track_buffer: Option<Bytes>,
    segment_track_name: Option<String>,
    init_track_name: Option<String>,
    pad: String,
    sequence: AtomicU64,
    media_info: Option<MediaInfo>,
    last: Option<(u64, u64)>,
}

#[derive(Clone)]
struct MediaInfo {
    codec_mime: String,
    width: Option<i32>,
    height: Option<i32>,
    channels: Option<i32>,
    sample_rate: Option<i32>,
}

fn get_codec_mime_from_caps(caps: &gst::CapsRef) -> String {
    let mime = gst_pbutils::codec_utils_caps_get_mime_codec(caps);
    mime.map(|s| s.to_string())
        .unwrap_or_else(|_| "application/octet-stream".to_string())
}

impl MediaInfo {
    fn new(caps: &gst::CapsRef) -> Self {
        let codec_mime = get_codec_mime_from_caps(caps);
        let s = caps.structure(0).unwrap();
        let width = s.get::<i32>("width").ok();
        let height = s.get::<i32>("height").ok();
        let channels = s.get::<i32>("channels").ok();
        let sample_rate = s.get::<i32>("rate").ok();

        Self {
            codec_mime,
            width,
            height,
            channels,
            sample_rate,
        }
    }
}

struct TrackWriter {
    buffer: BytesMut,
    object_id: u64,
    stream_id: Option<u64>,
    pad: gst::Pad,
    priority: u8,
}

impl TrackWriter {
    fn new(pad: gst::Pad, subscribe_id: u64, group_id: u64, publisher_priority: u8) -> TrackWriter {
        let mut buffer = BytesMut::with_capacity(1024);

        StreamHeader {
            header_type: StreamHeaderType::SubgroupId,
            subgroup_header: Some(SubgroupHeader {
                header_type: StreamHeaderType::SubgroupId,
                track_alias: subscribe_id,
                group_id,
                subgroup_id: Some(0),
                publisher_priority,
            }),
            fetch_header: None,
        }
        .encode(&mut buffer)
        .expect("Header Subgroup encode should succeed");

        TrackWriter {
            object_id: 0,
            buffer,
            stream_id: None,
            pad,
            priority: publisher_priority,
        }
    }

    fn append(&mut self, bytes: Bytes) {
        let mut buffer = BytesMut::with_capacity(1024);

        SubgroupObject {
            object_id_delta: self.object_id,
            payload_length: bytes.len(),
            status: Some(ObjectStatus::NormalObject),
        }
        .encode(&mut buffer)
        .expect("SubgroupObject encode should succeed");

        self.object_id += 1;

        self.buffer.extend(buffer);
        self.buffer.extend(bytes);
    }

    fn write(&mut self) -> Result<gst::FlowSuccess, gst::FlowError> {
        /*
         * Requesting a stream is a blocking call. See the open_stream
         * implementation in sink. Also, if the remote end reaches the
         * upper limit on open streams, stream request downstream will
         * block.
         */
        match request_stream(&self.pad, self.priority as i32) {
            Some(stream_id) => {
                let mut buffer = gst::Buffer::with_size(self.buffer.len()).unwrap();
                {
                    let buf = buffer.get_mut().unwrap();
                    {
                        let mut obuf = buf.map_writable().unwrap();
                        obuf.copy_from_slice(&self.buffer);
                    }
                    QuinnQuicMeta::add(buf, stream_id, false);
                }

                self.stream_id = Some(stream_id);

                self.pad.push(buffer)
            }
            None => Err(gst::FlowError::Error),
        }
    }

    fn last_object_id(&self) -> u64 {
        self.object_id
    }
}

impl Drop for TrackWriter {
    fn drop(&mut self) {
        if let Some(stream_id) = self.stream_id.take() {
            close_stream(&self.pad, stream_id);
        }
    }
}

pub struct MoqMux {
    srcpad: gst::Pad,
    canceller: Mutex<utils::Canceller>,
    settings: Mutex<Settings>,
    state: Mutex<State>,
    sink_pad_counter: AtomicU32,
    // Pad name -> TrackData
    track_data: Mutex<HashMap<String, TrackData>>,
    catalog: Mutex<Option<moq_catalog::Root>>,
}

#[glib::object_subclass]
impl ObjectSubclass for MoqMux {
    const NAME: &'static str = "GstMoqMux";
    type Type = super::MoqMux;
    type ParentType = gst::Bin;
    type Interfaces = (gst::ChildProxy,);

    fn with_class(klass: &Self::Class) -> Self {
        let templ = klass.pad_template("src").unwrap();
        let srcpad = gst::Pad::builder_from_template(&templ).build();

        Self {
            srcpad,
            canceller: Mutex::new(utils::Canceller::default()),
            settings: Mutex::new(Settings::default()),
            state: Mutex::new(State::default()),
            sink_pad_counter: AtomicU32::new(0),
            track_data: Mutex::new(HashMap::new()),
            catalog: Mutex::new(None),
        }
    }
}

impl GstObjectImpl for MoqMux {}

impl BinImpl for MoqMux {}

impl ObjectImpl for MoqMux {
    fn constructed(&self) {
        self.parent_constructed();

        self.obj()
            .add_pad(&self.srcpad)
            .expect("Failed to add src pad");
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
                    .nick("URL")
                    .blurb("MoQ relay URL")
                    .build(),
                glib::ParamSpecString::builder("namespace")
                    .nick("Namespace")
                    .blurb("MoQ namespace for tracks")
                    .build(),
                glib::ParamSpecUInt64::builder("fragment-duration")
                    .nick("Fragment Duration")
                    .blurb("CMAF fragment duration in milliseconds")
                    .default_value(DEFAULT_FRAGMENT_DURATION)
                    .build(),
                glib::ParamSpecUInt64::builder("chunk-duration")
                    .nick("Chunk Duration")
                    .blurb("Duration of each chunk in milliseconds")
                    .default_value(DEFAULT_CHUNK_DURATION)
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
            "fragment-duration" => {
                settings.fragment_duration = value.get::<u64>().unwrap();
            }
            "chunk-duration" => {
                settings.chunk_duration = value.get::<u64>().unwrap();
            }
            "namespace" => {
                settings.namespace =
                    TrackNamespace::from_utf8_path(value.get::<String>().unwrap().as_str());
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
            "fragment-duration" => settings.fragment_duration.to_value(),
            "chunk-duration" => settings.chunk_duration.to_value(),
            _ => unimplemented!(),
        }
    }
}

impl ChildProxyImpl for MoqMux {
    fn children_count(&self) -> u32 {
        let object = self.obj();
        object.num_pads() as u32
    }

    fn child_by_name(&self, name: &str) -> Option<glib::Object> {
        let object = self.obj();
        object
            .pads()
            .into_iter()
            .find(|p| p.name() == name)
            .map(|p| p.upcast())
    }

    fn child_by_index(&self, index: u32) -> Option<glib::Object> {
        let object = self.obj();
        object
            .pads()
            .into_iter()
            .nth(index as usize)
            .map(|p| p.upcast())
    }
}

impl ElementImpl for MoqMux {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Media over QUIC Multiplexer",
                "Source/Network/QUIC",
                "Multiplexes tracks/objects/groups for Media over QUIC",
                "Sanchayan Maity <sanchayan@centricular.com>",
            )
        });
        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_pad_template = gst::PadTemplate::with_gtype(
                "sink_%u",
                gst::PadDirection::Sink,
                gst::PadPresence::Request,
                &gst::Caps::new_any(),
                super::MoqMuxSinkPad::static_type(),
            )
            .unwrap();

            let src_pad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &gst::Caps::new_any(),
            )
            .unwrap();

            vec![sink_pad_template, src_pad_template]
        });

        PAD_TEMPLATES.as_ref()
    }

    fn request_new_pad(
        &self,
        templ: &gst::PadTemplate,
        _name: Option<&str>,
        _caps: Option<&gst::Caps>,
    ) -> Option<gst::Pad> {
        gst::info!(CAT, imp = self, "Requesting new sink pad");

        let pad_num = self.sink_pad_counter.fetch_add(1, Ordering::SeqCst);
        let pad_name = format!("sink_{}", pad_num);

        let sink_pad = gst::PadBuilder::<super::MoqMuxSinkPad>::from_template(templ)
            .event_function(move |pad, parent, event| {
                MoqMux::catch_panic_pad_function(
                    parent,
                    || false,
                    |mux| mux.sink_event(pad, parent, event),
                )
            })
            .name(&pad_name)
            .build();

        let settings = self.settings.lock().unwrap();
        let cmafmux = gst::ElementFactory::make("cmafmux")
            .property("fragment-duration", settings.fragment_duration)
            .property("chunk-duration", settings.chunk_duration)
            .property_from_str("header-update-mode", "update")
            .property("write-mehd", true)
            .build()
            .unwrap();
        drop(settings);

        let appsink = gst_app::AppSink::builder()
            .name(pad_name.clone())
            .buffer_list(true)
            .sync(true)
            .callbacks({
                let self_weak = self.downgrade();

                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |appsink| {
                        let self_ = match self_weak.upgrade() {
                            Some(this) => this,
                            None => return Ok(gst::FlowSuccess::Ok),
                        };

                        let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let buffer_list = sample.buffer_list_owned().expect("no buffer list");

                        let mut track_data = self_.track_data.lock().unwrap();
                        let track = track_data.get_mut(&pad_name).unwrap();

                        gst::trace!(
                            CAT,
                            imp = self_,
                            "Received buffer list with {} buffers",
                            buffer_list.len()
                        );

                        self_.on_new_sample(buffer_list, track)
                    })
                    .build()
            })
            .build();

        self.obj()
            .add_many([&cmafmux, appsink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&cmafmux, appsink.upcast_ref()]).unwrap();

        let muxer_sink = cmafmux.static_pad("sink").unwrap();
        sink_pad.set_target(Some(&muxer_sink)).unwrap();

        self.obj().add_pad(&sink_pad).unwrap();
        self.obj()
            .child_added(sink_pad.upcast_ref::<gst::Object>(), &sink_pad.name());

        let track_data = TrackData {
            init_track_buffer: None,
            segment_track_name: None,
            init_track_name: None,
            pad: sink_pad.name().to_string(),
            sequence: AtomicU64::new(INIT_TRACK_ID),
            media_info: None,
            last: None,
        };

        self.track_data
            .lock()
            .unwrap()
            .insert(sink_pad.name().to_string(), track_data);

        Some(sink_pad.upcast())
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        gst::info!(CAT, imp = self, "change state: {transition:?}");

        if let gst::StateChange::ReadyToPaused = transition {
            match self.setup() {
                Ok((session, (reader, writer))) => {
                    let writer = self.publish_track_namespace(writer)?;

                    let (tx_quit, rx_quit): (oneshot::Sender<()>, oneshot::Receiver<()>) =
                        oneshot::channel();

                    let self_ = self.ref_counted();
                    let ctrl_handler = Builder::new()
                        .name(CTRL_HANDLER_THREAD.to_string())
                        .spawn(move || {
                            self_.handle_ctrl_messages(reader, rx_quit);
                            gst::debug!(CAT, imp = self_, "Control message handler thread exit");
                        })
                        .unwrap();

                    let mut state = self.state.lock().unwrap();
                    *state = State::Started(Started {
                        session,
                        writer,
                        ctrl_handler: Some(ctrl_handler),
                        thread_quit: Some(tx_quit),
                        subscriber_ids: HashMap::new(),
                    });

                    self.populate_track_data();

                    gst::info!(CAT, imp = self, "MoQ setup done");
                }
                Err(err) => {
                    gst::error!(CAT, imp = self, "MoQ setup failed: {err:?}");
                    return Err(gst::StateChangeError);
                }
            }
        }

        let ret = self.parent_change_state(transition)?;

        if transition == gst::StateChange::ReadyToPaused
            || transition == gst::StateChange::PlayingToPaused
        {
            return Ok(gst::StateChangeSuccess::NoPreroll);
        }

        if transition == gst::StateChange::ReadyToNull {
            self.publisher_done();
        }

        Ok(ret)
    }
}

impl MoqMux {
    // Request the QUIC connection or WebTransport session from downstream
    fn setup_shared_session(&self) -> Result<QuinnConnection, gst::ErrorMessage> {
        gst::debug!(CAT, imp = self, "Requesting Quinn Connection Context");

        let mut q = gst::query::Context::new(QUINN_CONNECTION_CONTEXT);
        if self.srcpad.peer_query(&mut q) {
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

    fn publish_catalog(
        &self,
        catalog: &moq_catalog::Root,
        subscriber_id: u64,
    ) -> Result<(), gst::ErrorMessage> {
        gst::debug!(CAT, imp = self, "Publishing catalog");

        let catalog_str =
            serde_json::to_string_pretty(&catalog).expect("Catalog to JSON must succeed");

        let mut track_writer = TrackWriter::new(
            self.srcpad.clone(),
            subscriber_id,
            0,
            DEFAULT_PUBLISHER_PRIORITY,
        );
        track_writer.append(catalog_str.into());

        track_writer
            .write()
            .map(|_| {
                gst::debug!(CAT, imp = self, "Published catalog");
            })
            .map_err(|err| {
                gst::error_msg!(
                    gst::ResourceError::Failed,
                    ["Failed to write Catalog {err:?}"]
                )
            })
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
                            ["Failed to send server setup message"]
                        ));
                    }
                    Err(err) => {
                        return Err(gst::error_msg!(
                            gst::ResourceError::Failed,
                            ["Failed to send server setup message: {err:?}"]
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

    fn setup(&self) -> Result<(Session, (Reader, Writer)), gst::ErrorMessage> {
        let shared_session = self.setup_shared_session()?;
        let session = self.open_session(shared_session);
        let (reader, writer) = self.setup_moq_session(&session)?;

        Ok((session, (reader, writer)))
    }

    fn publish_track_namespace(&self, mut writer: Writer) -> Result<Writer, gst::StateChangeError> {
        let settings = self.settings.lock().unwrap();
        let namespace = settings.namespace.clone();
        drop(settings);

        gst::info!(CAT, imp = self, "Publishing track namespace: {namespace}");

        let publish_namespace: message::Message = message::PublishNamespace {
            // See Section 9.1. We only ever initiate the connection and
            // won't support multiple streams from a single publisher.
            id: 0,
            track_namespace: namespace.clone(),
            params: Default::default(),
        }
        .into();

        if let Err(err) = RUNTIME.block_on(async { writer.encode(&publish_namespace).await }) {
            gst::error!(
                CAT,
                imp = self,
                "Failed to publish track namespace: {err:?}"
            );
            return Err(gst::StateChangeError);
        }

        gst::info!(CAT, imp = self, "Published track namespace: {namespace}");

        Ok(writer)
    }

    fn populate_track_data(&self) {
        let mut track_data = self.track_data.lock().unwrap();

        for (pad_name, track_data) in track_data.iter_mut() {
            let pad = self
                .obj()
                .static_pad(pad_name)
                .unwrap()
                .downcast::<super::MoqMuxSinkPad>()
                .unwrap();

            let track_name = pad
                .imp()
                .settings
                .lock()
                .unwrap()
                .track_name
                .clone()
                .unwrap_or_else(|| pad_name.clone());
            let init_track_name = format!("{}_init.mp4", track_name);
            let segment_track_name = format!("{}.m4s", track_name);

            track_data.init_track_name = Some(init_track_name);
            track_data.segment_track_name = Some(segment_track_name);
        }
    }

    fn create_catalog(&self) -> Result<(), gst::ErrorMessage> {
        let settings = self.settings.lock().unwrap();
        let namespace = settings.namespace.clone();
        drop(settings);

        let mut tracks = Vec::new();
        let mut track_data = self.track_data.lock().unwrap();

        for (pad_name, track) in track_data.iter_mut() {
            let Some(media_info) = track.media_info.as_ref() else {
                return Err(gst::error_msg!(
                    gst::ResourceError::Failed,
                    ["Missing media info for track on pad {pad_name}"]
                ));
            };

            let mut selection_params = moq_catalog::SelectionParam {
                codec: Some(media_info.codec_mime.clone()),
                ..Default::default()
            };

            if let (Some(width), Some(height)) = (media_info.width, media_info.height) {
                selection_params.width = Some(width as u32);
                selection_params.height = Some(height as u32);
            }

            if let Some(channels) = media_info.channels {
                selection_params.channel_config = Some(channels.to_string());
            }
            if let Some(sample_rate) = media_info.sample_rate {
                selection_params.samplerate = Some(sample_rate as u32);
            }

            let catalog_track = moq_catalog::Track {
                init_track: track.init_track_name.clone(),
                name: track.segment_track_name.clone().unwrap(),
                namespace: Some(namespace.clone().to_string()),
                packaging: Some(moq_catalog::TrackPackaging::Cmaf),
                render_group: Some(1),
                selection_params,
                ..Default::default()
            };

            tracks.push(catalog_track);
        }

        let catalog = moq_catalog::Root {
            version: 1,
            streaming_format: 1,
            streaming_format_version: "0.2".to_string(),
            streaming_delta_updates: true,
            common_track_fields: moq_catalog::CommonTrackFields::from_tracks(&mut tracks),
            tracks,
        };

        gst::info!(CAT, imp = self, "Created catalog {catalog:?}");

        *self.catalog.lock().unwrap() = Some(catalog);

        Ok(())
    }

    fn publisher_done(&self) {
        gst::info!(CAT, imp = self, "Stopping");

        let mut state = self.state.lock().unwrap();
        let State::Started(ref mut state) = *state else {
            return;
        };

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

        for s_id in state.subscriber_ids.values() {
            let s_ok: message::Message = message::PublishDone {
                id: *s_id,
                status_code: CONNECTION_CLOSE_CODE as u64,
                reason: ReasonPhrase(CONNECTION_CLOSE_MSG.to_string()),
                stream_count: 0, // TODO: Update with the actual number of streams requested
            }
            .into();

            RUNTIME.block_on(async {
                if let Err(err) = state.writer.encode(&s_ok).await {
                    gst::warning!(
                        CAT,
                        imp = self,
                        "Failed to write SubscribeDone: {err:?} for subscriber_id: {s_id}"
                    );
                }
            });

            gst::debug!(CAT, imp = self, "SubscribeDone for subscriber_id: {s_id}");
        }

        let settings = self.settings.lock().unwrap();
        let namespace = settings.namespace.clone();
        drop(settings);

        gst::debug!(CAT, imp = self, "Publish track namespace done: {namespace}");

        let namespace_done: message::Message = message::PublishNamespaceDone {
            track_namespace: namespace,
        }
        .into();

        if let Err(err) = RUNTIME.block_on(async { state.writer.encode(&namespace_done).await }) {
            gst::error!(
                CAT,
                imp = self,
                "Failed to publish track namespace done: {err:?}"
            );
        }

        gst::debug!(CAT, imp = self, "Closing MoQ session");
        state.writer.close();
        state
            .session
            .close(CONNECTION_CLOSE_CODE, CONNECTION_CLOSE_MSG.as_bytes());

        gst::info!(CAT, imp = self, "Closed MoQ session");
    }

    fn on_new_sample(
        &self,
        mut buffer_list: gst::BufferList,
        track: &mut TrackData,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = self.state.lock().unwrap();
        let State::Started(ref mut state) = *state else {
            gst::error!(CAT, imp = self, "Not in started state");
            return Err(gst::FlowError::Error);
        };

        assert!(!buffer_list.is_empty());

        let pad: gst::Pad = self.obj().static_pad(&track.pad).unwrap();
        let moqmux_sinkpad = pad.clone().downcast::<super::MoqMuxSinkPad>().unwrap();
        let priority = moqmux_sinkpad
            .imp()
            .settings
            .lock()
            .unwrap()
            .priority
            .unwrap_or(DEFAULT_PUBLISHER_PRIORITY);

        let segment_track_name = track.segment_track_name.as_ref().unwrap().clone();
        let init_track_name = track.init_track_name.as_ref().unwrap().clone();

        let first = buffer_list.get(0).unwrap();
        if first
            .flags()
            .contains(gst::BufferFlags::DISCONT | gst::BufferFlags::HEADER)
        {
            let map = first.map_readable().unwrap();
            track.init_track_buffer = Some(Bytes::copy_from_slice(&map));
            drop(map);

            buffer_list.make_mut().remove(0..1);
        }

        // Till we have a subscriber, there is no way for us to send the buffers.
        if let Some(init_subscriber_id) = state.subscriber_ids.get(&init_track_name) {
            if let Some(buffer) = track.init_track_buffer.take() {
                self.write_init_track(&track.pad, buffer, *init_subscriber_id, priority)?;
            }
        };

        if buffer_list.is_empty() {
            return Ok(gst::FlowSuccess::Ok);
        }

        let Some(track_subscriber_id) = state.subscriber_ids.get(&segment_track_name) else {
            gst::trace!(CAT, imp = self, "No subscriber id for pad {}", track.pad);
            return Ok(gst::FlowSuccess::Ok);
        };

        let segment_sequence = track.sequence.fetch_add(1, Ordering::SeqCst);
        let mut track_writer = TrackWriter::new(
            self.srcpad.clone(),
            *track_subscriber_id,
            segment_sequence,
            priority,
        );

        for buffer in buffer_list.iter() {
            let map = buffer.map_readable().unwrap();
            track_writer.append(Bytes::copy_from_slice(&map));
        }

        track_writer.write()?;

        let last_object_id = track_writer.last_object_id();

        gst::trace!(
            CAT,
            imp = self,
            "Published group {} object {} for pad {}",
            segment_sequence,
            last_object_id,
            track.pad
        );

        track.last = Some((segment_sequence, last_object_id));

        Ok(gst::FlowSuccess::Ok)
    }

    fn write_init_track(
        &self,
        track_pad: &str,
        bytes: Bytes,
        init_subscriber_id: u64,
        priority: u8,
    ) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut init_track_writer = TrackWriter::new(
            self.srcpad.clone(),
            init_subscriber_id,
            INIT_TRACK_ID,
            priority,
        );

        init_track_writer.append(bytes);
        init_track_writer.write()?;

        gst::debug!(
            CAT,
            imp = self,
            "Wrote init segment for track {}",
            track_pad
        );

        Ok(gst::FlowSuccess::Ok)
    }

    fn sink_event(
        &self,
        pad: &super::MoqMuxSinkPad,
        parent: Option<&impl IsA<gst::Object>>,
        event: gst::Event,
    ) -> bool {
        if let gst::EventView::Caps(caps) = event.view() {
            let caps = caps.caps();

            gst::debug!(
                CAT,
                imp = self,
                "Received caps event on pad {}: {:?}",
                pad.name(),
                caps
            );

            let media_info = MediaInfo::new(caps);
            let mut track_data = self.track_data.lock().unwrap();

            let create_catalog = if let Some(track) = track_data.get_mut(&pad.name().to_string()) {
                track.media_info = Some(media_info);
                gst::debug!(
                    CAT,
                    imp = self,
                    "Updated media info for track {}",
                    pad.name()
                );

                track_data.values().all(|t| t.media_info.is_some())
            } else {
                false
            };
            drop(track_data);

            if create_catalog {
                gst::debug!(
                    CAT,
                    imp = self,
                    "All tracks have media info, creating catalog"
                );

                if let Err(e) = self.create_catalog() {
                    gst::element_imp_error!(
                        self,
                        gst::ResourceError::Failed,
                        ["Failed to create Catalog: {e:?}"]
                    );
                }
            }
        }

        gst::Pad::event_default(pad, parent, event)
    }

    fn handle_ctrl_messages(&self, mut reader: Reader, mut receiver: oneshot::Receiver<()>) {
        gst::debug!(CAT, imp = self, "Starting control message handler thread");

        loop {
            let (res, quit): (Option<message::Message>, bool) = RUNTIME.block_on(async {
                tokio::select! {
                        biased;
                        quit = &mut receiver => match quit {
                            Ok(_) => (None, true),
                            Err(e) => {
                                gst::error!(CAT, imp = self, "Error in oneshot channel {e:?}");
                                (None, true)
                            },
                        },
                        res = reader.decode::<message::Message>() => {
                            match res {
                                Ok(s) => (s, false),
                                Err(e) => {
                                    gst::error!(CAT, imp = self, "Failed to decode message {e:?}");
                                    (None, false)
                                },
                            }
                        },
                }
            });

            if quit {
                break;
            }

            if let Some(s) = res {
                match s {
                    message::Message::Subscribe(s) => {
                        gst::debug!(CAT, imp = self, "{s:?}");

                        let subscriber_id = s.id;
                        let track_name = s.track_name.clone();

                        gst::info!(
                            CAT,
                            imp = self,
                            "Subscription for track {track_name} with id: {subscriber_id}"
                        );

                        let mut state = self.state.lock().unwrap();
                        if let State::Started(ref mut state) = *state {
                            // See `Catalog` section of WARP Streaming Format.
                            if track_name == CATALOG_TRACK {
                                let stream_start_evt = gst::event::StreamStart::builder("catalog")
                                    .group_id(gst::GroupId::next())
                                    .build();
                                self.srcpad.push_event(stream_start_evt);

                                let segment_evt =
                                    gst::event::Segment::new(&gst::FormattedSegment::<
                                        gst::ClockTime,
                                    >::new(
                                    ));
                                self.srcpad.push_event(segment_evt);

                                let catalog = self.catalog.lock().unwrap();
                                let catalog =
                                    catalog.as_ref().expect("Catalog should be available");

                                if let Err(e) = self.publish_catalog(catalog, subscriber_id) {
                                    gst::element_imp_error!(
                                        self,
                                        gst::ResourceError::Failed,
                                        ["Failed to publish Catalog: {e:?}"]
                                    );
                                }
                            }

                            state.subscriber_ids.insert(track_name, subscriber_id);

                            let s_ok: message::Message = message::SubscribeOk {
                                id: subscriber_id,
                                track_alias: subscriber_id,
                                expires: 0,
                                group_order: message::GroupOrder::Ascending,
                                content_exists: false,
                                largest_location: None,
                                params: Default::default(),
                            }
                            .into();

                            RUNTIME.block_on(async {
                                if let Err(err) = state.writer.encode(&s_ok).await {
                                    gst::warning!(
                                        CAT,
                                        imp = self,
                                        "Failed to write SubscribeOK: {err:?}"
                                    );
                                }
                            });
                        }
                    }
                    message::Message::Unsubscribe(u) => {
                        gst::info!(CAT, imp = self, "Unsubscribe {u:?}");

                        let unsubscribe_id = u.id;
                        gst::info!(
                            CAT,
                            imp = self,
                            "Unsubscribe track with id: {unsubscribe_id}"
                        );

                        let mut state = self.state.lock().unwrap();
                        if let State::Started(ref mut state) = *state {
                            state.subscriber_ids.retain(|_, v| *v != unsubscribe_id);
                        }
                    }
                    message::Message::PublishNamespaceOk(a) => {
                        gst::info!(CAT, imp = self, "PublishNamespaceOk {a:?}");
                    }
                    message::Message::PublishNamespaceError(a) => {
                        gst::info!(CAT, imp = self, "PublishNamespaceError {a:?}");
                    }
                    message::Message::PublishNamespaceCancel(c) => {
                        gst::info!(CAT, imp = self, "PublishNamespaceCancel {c:?}");
                    }
                    m => {
                        gst::warning!(CAT, imp = self, "Unhandled control message: {m:?}");
                    }
                }
            }
        }

        gst::info!(CAT, imp = self, "Quit control message handler thread");
    }
}
