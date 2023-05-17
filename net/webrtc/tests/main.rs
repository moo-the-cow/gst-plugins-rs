// SPDX-License-Identifier: LGPL-2.1-or-later

use gst::glib;
use gst::prelude::*;

use gst_plugin_webrtc_signalling::handlers::Handler;
use gst_plugin_webrtc_signalling::server::Server;
use gstrswebrtc::webrtcsink::WebRTCSinkCongestionControl;
use gstrswebrtc::RUNTIME;

use once_cell::sync::Lazy;

use std::sync::{mpsc, Arc, Condvar, Mutex};

mod stamper;
use stamper::{StampChecker, Stamper, STAMP};

// Use port 8444 to prevent conflicts with other tests
const SIGNALLER_URI: &str = "ws://127.0.0.1:8444";

pub static CAT: Lazy<gst::DebugCategory> = Lazy::new(|| {
    gst::DebugCategory::new(
        "webrtctest",
        gst::DebugColorFlags::empty(),
        Some("WebRTC Test Suite"),
    )
});

#[test]
fn main() {
    gst::init().unwrap();
    gstrswebrtc::plugin_register_static().unwrap();

    let (peer_id_tx, mut peer_id_rx) = mpsc::channel();
    let (listening_tx, listening_rx) = mpsc::channel();
    let server_handle = RUNTIME.spawn(signalling_server_loop(listening_tx, peer_id_tx));
    listening_rx.recv().unwrap();

    let decoding_caps = gst_audio::AudioCapsBuilder::new()
        .channels(1)
        .rate(8_000)
        .build();

    let passthrough_caps = gst::Caps::new_any();

    test_minimal_end_2_end(&mut peer_id_rx, &decoding_caps);
    test_minimal_end_2_end(&mut peer_id_rx, &passthrough_caps);

    test_encoded_filter(&mut peer_id_rx, &decoding_caps);
    test_encoded_filter(&mut peer_id_rx, &passthrough_caps);

    gst::debug!(CAT, "Stopping Signalling Server...");
    server_handle.abort();
    gst::debug!(CAT, "Signalling Server Stopped");
}

async fn signalling_server_loop(listening_tx: mpsc::Sender<()>, peer_id_tx: mpsc::Sender<String>) {
    let server = Server::spawn(|stream| Handler::new(stream));

    let addr = SIGNALLER_URI.strip_prefix("ws://").unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    gst::debug!(CAT, "Listening on: {addr}");
    listening_tx.send(()).unwrap();

    while let Ok((stream, _)) = listener.accept().await {
        let mut server_clone = server.clone();

        let address = match stream.peer_addr() {
            Ok(address) => address,
            Err(err) => {
                gst::warning!(CAT, "Connected peer with no address: {err}");
                continue;
            }
        };

        gst::debug!(CAT, "Accepting connection from {address}");
        let peer_id = server_clone.accept_async(stream).await.unwrap();
        peer_id_tx.send(peer_id.clone()).unwrap();
        gst::debug!(CAT, "Delivered {peer_id} to {address}");
    }
}

pub fn test_minimal_end_2_end(peer_id_rx: &mut mpsc::Receiver<String>, sink_caps: &gst::Caps) {
    gst::debug!(
        CAT,
        "Starting test_minimal_end_2_end. Decoding: {}",
        !sink_caps.is_any(),
    );

    // webrtcsink
    let pipeline_sink = gst::Pipeline::builder().name("pipeline_sink").build();
    let audio_src = gst::ElementFactory::make("audiotestsrc").build().unwrap();
    let webrtcsink = gst::ElementFactory::make("webrtcsink")
        .property("congestion-control", WebRTCSinkCongestionControl::Disabled)
        .property("stun-server", None::<String>)
        .build()
        .unwrap();

    pipeline_sink
        .add_many(&[&audio_src, webrtcsink.upcast_ref()])
        .unwrap();
    gst::Element::link_many(&[&audio_src, webrtcsink.upcast_ref()]).unwrap();

    let signaller_sink = webrtcsink.property::<glib::Object>("signaller");
    signaller_sink.set_property("uri", SIGNALLER_URI);

    pipeline_sink.set_state(gst::State::Playing).unwrap();
    let producer_id = peer_id_rx.recv().unwrap();
    gst::debug!(CAT, "Got producer id {producer_id}");

    // webrtcsrc
    let webrtcsrc = gst::ElementFactory::make("webrtcsrc")
        .property("stun-server", None::<String>)
        .build()
        .unwrap();

    let signaller_src = webrtcsrc.property::<glib::Object>("signaller");
    signaller_src.set_property("uri", SIGNALLER_URI);
    signaller_src.set_property("producer-peer-id", producer_id);

    let (pad_tx, pad_rx) = mpsc::channel();
    let pad_tx = Arc::new(Mutex::new(pad_tx));
    let pad_added_cvar_pair = Arc::new((Mutex::new(false), Condvar::new()));
    let pad_added_cvar_pair_cl = Arc::clone(&pad_added_cvar_pair);
    webrtcsrc.connect_pad_added(move |_, pad| {
        gst::debug!(CAT, "Got Pad: {}", pad.name());

        pad_tx.lock().unwrap().send(pad.clone()).unwrap();

        let (lock, cvar) = &*pad_added_cvar_pair_cl;
        let mut pad_added = lock.lock().unwrap();
        while !*pad_added {
            pad_added = cvar.wait(pad_added).unwrap();
        }

        gst::debug!(CAT, "Pad added notified");
    });

    let mut h_src = gst_check::Harness::with_element(&webrtcsrc, None, None);
    h_src.use_systemclock();
    h_src.set_sink_caps(sink_caps.clone());

    h_src.play();

    let consumer_id = peer_id_rx.recv().unwrap();
    gst::debug!(CAT, "Got consumer id {consumer_id}");

    gst::debug!(CAT, "Awaiting Pad from WebRTCSrc");
    let pad = pad_rx.recv().unwrap();

    h_src.add_element_src_pad(&pad);
    gst::debug!(CAT, "WebRTCSrc Pad linked to harness");

    let (lock, cvar) = &*pad_added_cvar_pair;
    let mut pad_added = lock.lock().unwrap();
    *pad_added = true;
    cvar.notify_one();
    drop(pad_added);

    gst::debug!(CAT, "Awaiting StreamStart from WebRTCSrc");
    assert_eq!(
        h_src.pull_event().unwrap().type_(),
        gst::EventType::StreamStart,
    );

    gst::debug!(CAT, "Awaiting Buffer from WebRTCSrc");
    let _ = h_src.pull().unwrap();
    gst::info!(CAT, "Got Buffer");

    gst::debug!(CAT, "Tearing down Harness for WebRTCSrc");
    drop(h_src);

    gst::debug!(CAT, "Setting Pipeline for WebRTCSink to Null");
    pipeline_sink.set_state(gst::State::Null).unwrap();

    gst::debug!(CAT, "test_minimal_end_2_end complete");
}

pub fn test_encoded_filter(peer_id_rx: &mut mpsc::Receiver<String>, sink_caps: &gst::Caps) {
    gst::debug!(
        CAT,
        "Starting test_encoded_filter. Decoding: {}",
        !sink_caps.is_any(),
    );

    // webrtcsink
    let pipeline_sink = gst::Pipeline::builder().name("pipeline_sink").build();
    let audio_src = gst::ElementFactory::make("audiotestsrc").build().unwrap();
    let webrtcsink = gst::ElementFactory::make("webrtcsink")
        .property("congestion-control", WebRTCSinkCongestionControl::Disabled)
        .property("stun-server", None::<String>)
        .build()
        .unwrap();

    let consumer_id = Arc::new(Mutex::new(String::new()));
    let consumer_id_cl = consumer_id.clone();
    webrtcsink.connect("request-encoded-filter", false, move |args| {
        let consumer_id = args[1].get::<Option<String>>().unwrap();
        if let Some(consumer_id) = consumer_id.as_ref() {
            assert_eq!(*consumer_id, *consumer_id_cl.lock().unwrap());
        }
        let pad_name = args[2].get::<String>().unwrap();
        let caps = args[3].get::<gst::Caps>().unwrap();
        assert!(pad_name.starts_with("audio_"));
        gst::debug!(
            CAT,
            "Producer calling `request-encoded-filter` for consumer {consumer_id:?}, pad {pad_name}, caps {caps:?}",
        );

        Some(Stamper::default().into())
    });

    pipeline_sink
        .add_many(&[&audio_src, webrtcsink.upcast_ref()])
        .unwrap();
    gst::Element::link_many(&[&audio_src, webrtcsink.upcast_ref()]).unwrap();

    let signaller_sink = webrtcsink.property::<glib::Object>("signaller");
    signaller_sink.set_property("uri", SIGNALLER_URI);

    pipeline_sink.set_state(gst::State::Playing).unwrap();
    let producer_id = peer_id_rx.recv().unwrap();
    gst::debug!(CAT, "Got producer id {producer_id}");

    // webrtcsrc
    let webrtcsrc = gst::ElementFactory::make("webrtcsrc")
        .property("stun-server", None::<String>)
        .build()
        .unwrap();
    let (stamp_checker, checked_rx) = StampChecker::new();
    let producer_id_cl = producer_id.clone();
    webrtcsrc.connect("request-encoded-filter", false, move |args| {
        let producer_id = args[1].get::<String>().unwrap();
        assert_eq!(producer_id, producer_id_cl);
        let pad_name = args[2].get::<String>().unwrap();
        assert!(pad_name.starts_with("audio_"));
        let caps = args[3].get::<gst::Caps>().unwrap();
        gst::debug!(
            CAT,
            "Consumer calling `request-encoded-filter` for producer {producer_id}, pad {pad_name}, caps {caps:?}",
        );

        Some(stamp_checker.clone().into())
    });

    let signaller_src = webrtcsrc.property::<glib::Object>("signaller");
    signaller_src.set_property("uri", SIGNALLER_URI);
    signaller_src.set_property("producer-peer-id", producer_id);

    let (pad_tx, pad_rx) = mpsc::channel();
    let pad_tx = Arc::new(Mutex::new(pad_tx));
    let pad_added_cvar_pair = Arc::new((Mutex::new(false), Condvar::new()));
    let pad_added_cvar_pair_cl = Arc::clone(&pad_added_cvar_pair);
    webrtcsrc.connect_pad_added(move |_, pad| {
        gst::debug!(CAT, "Got Pad: {}", pad.name());

        pad_tx.lock().unwrap().send(pad.clone()).unwrap();

        let (lock, cvar) = &*pad_added_cvar_pair_cl;
        let mut pad_added = lock.lock().unwrap();
        while !*pad_added {
            pad_added = cvar.wait(pad_added).unwrap();
        }

        gst::debug!(CAT, "Pad added notified");
    });

    let mut h_src = gst_check::Harness::with_element(&webrtcsrc, None, None);
    h_src.use_systemclock();
    h_src.set_sink_caps(sink_caps.clone());

    h_src.play();

    *consumer_id.lock().unwrap() = peer_id_rx.recv().unwrap();
    gst::debug!(CAT, "Got consumer id {}", *consumer_id.lock().unwrap());

    gst::debug!(CAT, "Awaiting Pad from WebRTCSrc");
    let pad = pad_rx.recv().unwrap();
    h_src.add_element_src_pad(&pad);
    gst::debug!(CAT, "WebRTCSrc Pad linked to harness");

    let (lock, cvar) = &*pad_added_cvar_pair;
    let mut pad_added = lock.lock().unwrap();
    *pad_added = true;
    cvar.notify_one();
    drop(pad_added);

    gst::debug!(CAT, "Awaiting StreamStart from WebRTCSrc");
    assert_eq!(
        h_src.pull_event().unwrap().type_(),
        gst::EventType::StreamStart,
    );

    gst::debug!(CAT, "Awaiting Buffer from WebRTCSrc");
    let _ = h_src.pull().unwrap();
    gst::info!(CAT, "Got Buffer");

    gst::debug!(CAT, "Awaiting stamp");
    let stamp = checked_rx.recv().unwrap();
    gst::info!(CAT, "Got stamp {stamp}");
    assert_eq!(stamp, STAMP);

    gst::debug!(CAT, "Tearing down Harness for WebRTCSrc");
    drop(h_src);

    gst::debug!(CAT, "Setting Pipeline for WebRTCSink to Null");
    pipeline_sink.set_state(gst::State::Null).unwrap();

    gst::debug!(CAT, "test_encoded_filter complete");
}
