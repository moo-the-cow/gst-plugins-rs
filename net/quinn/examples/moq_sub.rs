use clap::Parser;
use gst::glib;
use gst::prelude::*;
use std::sync::LazyLock;
use url::Url;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "gst-moq-sub",
        gst::DebugColorFlags::empty(),
        Some("gst-moq-sub"),
    )
});

static DEFAULT_MOQ_ALPN: &str = "moq-00";
static DEFAULT_MOQ_SCHEME: &str = "moqt";
static DEFAULT_MOQ_RELAY_ADDR: &str = "127.0.0.1";
static DEFAULT_MOQ_RELAY_PORT: u16 = 4443;

static DEFAULT_SERVER_NAME: &str = "localhost";
static DEFAULT_BIND_ADDR: &str = "0.0.0.0";
static DEFAULT_BIND_PORT: u16 = 0;
static DEFAULT_MOQ_NAMESPACE: &str = "bbb";

#[derive(Parser, Debug)]
#[command(name = "gst-moq-sub")]
#[command(version = "0.1")]
#[command(about = "Code for testing Media over QUIC", long_about = None)]
struct Cli {
    #[clap(long, short, action)]
    webtransport: bool,
}

fn connect_overrun(pipeline: &gst::Pipeline, queue: &gst::Element) {
    let pipeline_weak = pipeline.downgrade();
    queue.connect("overrun", false, move |args| {
        let pipeline = match pipeline_weak.upgrade() {
            Some(element) => element,
            None => return None,
        };

        let queue = args[0]
            .get::<gst::Element>()
            .expect("First argument to overrun must be a queue");

        let cur_level_bytes = queue.property::<u32>("current-level-bytes");
        let cur_level_buffers = queue.property::<u32>("current-level-buffers");
        let cur_level_time = queue.property::<u64>("current-level-time");

        gst::info!(
            CAT,
            "Queue {} overrun, bytes: {}, buffers: {}, time: {}",
            queue.name(),
            cur_level_bytes,
            cur_level_buffers,
            cur_level_time
        );

        let dot_name = format!("{}-overrun", queue.name()).to_string();

        pipeline.debug_to_dot_file_with_ts(gst::DebugGraphDetails::all(), dot_name);

        None
    });
}

fn sink_bin(pipeline: &gst::Pipeline, bin_name: String) -> gst::Bin {
    let bin = gst::Bin::builder().name(bin_name.clone()).build();

    let queue = gst::ElementFactory::make("queue").build().unwrap();
    let decode = gst::ElementFactory::make("decodebin").build().unwrap();

    connect_overrun(pipeline, &queue);

    decode.set_property("force-sw-decoders", true);
    decode.set_property("expose-all-streams", false);

    if bin_name.contains("video") {
        let caps = gst::Caps::builder("video/x-h264").build();
        decode.set_property("caps", caps);
    } else {
        let caps = gst::Caps::builder("audio/mpeg").build();
        decode.set_property("caps", caps);
    }

    queue.set_property_from_str("leaky", "downstream");
    queue.set_property("max-size-buffers", 0u32);
    queue.set_property("max-size-bytes", 0u32);
    queue.set_property("max-size-time", 10 * gst::ClockTime::SECOND);

    bin.add(&queue).unwrap();
    bin.add(&decode).unwrap();

    queue.link(&decode).unwrap();

    queue.sync_state_with_parent().unwrap();
    decode.sync_state_with_parent().unwrap();

    let queue_sinkpad = queue.static_pad("sink").unwrap();
    let sinkpad = gst::GhostPad::builder(gst::PadDirection::Sink)
        .name("sink")
        .build();
    sinkpad.set_target(Some(&queue_sinkpad)).unwrap();

    bin.add_pad(&sinkpad).unwrap();

    let bin_weak = bin.downgrade();
    let pipeline_weak = pipeline.downgrade();

    decode.connect("pad-added", false, move |args| {
        let pipeline = match pipeline_weak.upgrade() {
            Some(self_) => self_,
            None => return None,
        };
        let bin = match bin_weak.upgrade() {
            Some(self_) => self_,
            None => return None,
        };

        let pad = args[1]
            .get::<gst::Pad>()
            .expect("Second argument to pad-added must be pad");
        gst::info!(CAT, "decodebin pad {} added", pad.name());

        pipeline.debug_to_dot_file_with_ts(gst::DebugGraphDetails::all(), "decodebin-pad-added");

        let caps = pad.current_caps().unwrap();
        let s = caps.structure(0).unwrap();

        let queue = gst::ElementFactory::make("queue").build().unwrap();
        queue.set_property_from_str("leaky", "downstream");
        queue.set_property("max-size-buffers", 0u32);
        queue.set_property("max-size-bytes", 0u32);
        queue.set_property("max-size-time", 10 * gst::ClockTime::SECOND);

        connect_overrun(&pipeline, &queue);

        let (parser, decoder, convert, q, sink) = if s.name().contains("video") {
            let parser = gst::ElementFactory::make("h264parse").build().unwrap();
            let decoder = gst::ElementFactory::make("avdec_h264").build().unwrap();
            let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
            let queue = gst::ElementFactory::make("queue").build().unwrap();
            let sink = gst::ElementFactory::make("autovideosink").build().unwrap();

            convert.set_property("n-threads", 4u32);

            (parser, decoder, convert, queue, sink)
        } else {
            let parser = gst::ElementFactory::make("aacparse").build().unwrap();
            let decoder = gst::ElementFactory::make("fdkaacdec").build().unwrap();
            let convert = gst::ElementFactory::make("audioconvert").build().unwrap();
            let queue = gst::ElementFactory::make("queue").build().unwrap();
            let sink = gst::ElementFactory::make("autoaudiosink").build().unwrap();
            (parser, decoder, convert, queue, sink)
        };

        // FIXME?
        sink.set_property("sync", false);

        q.set_property_from_str("leaky", "downstream");
        q.set_property("max-size-buffers", 0u32);
        q.set_property("max-size-bytes", 0u32);
        q.set_property("max-size-time", 10 * gst::ClockTime::SECOND);

        connect_overrun(&pipeline, &q);

        bin.add(&queue).unwrap();
        bin.add(&parser).unwrap();
        bin.add(&decoder).unwrap();
        bin.add(&convert).unwrap();
        bin.add(&q).unwrap();
        bin.add(&sink).unwrap();

        queue.link(&parser).unwrap();
        parser.link(&decoder).unwrap();
        decoder.link(&convert).unwrap();
        convert.link(&q).unwrap();
        q.link(&sink).unwrap();

        queue.sync_state_with_parent().unwrap();
        parser.sync_state_with_parent().unwrap();
        decoder.sync_state_with_parent().unwrap();
        convert.sync_state_with_parent().unwrap();
        q.sync_state_with_parent().unwrap();
        sink.sync_state_with_parent().unwrap();

        let sinkpad = queue.static_pad("sink").unwrap();
        pad.link(&sinkpad).unwrap();

        None
    });

    bin
}

fn main() {
    let cli = Cli::parse();

    gst::init().unwrap();

    let pipeline = gst::Pipeline::new();
    let context = glib::MainContext::default();
    let main_loop = glib::MainLoop::new(Some(&context), false);

    let quicsrc = if cli.webtransport {
        gst::ElementFactory::make("quinnwtclientsrc")
            .name("moq-src")
            .build()
            .unwrap()
    } else {
        gst::ElementFactory::make("quinnquicsrc")
            .name("moq-src")
            .build()
            .unwrap()
    };

    let demux = gst::ElementFactory::make("moqdemux")
        .name("moq-demux")
        .build()
        .unwrap();

    let moq_scheme = if cli.webtransport {
        "https"
    } else {
        DEFAULT_MOQ_SCHEME
    };

    let relay_url = Url::parse(
        format!(
            "{}://{}:{}/{}",
            moq_scheme, DEFAULT_MOQ_RELAY_ADDR, DEFAULT_MOQ_RELAY_PORT, DEFAULT_MOQ_NAMESPACE
        )
        .as_str(),
    )
    .unwrap();

    if !cli.webtransport {
        let address = relay_url.host().unwrap();
        let port = relay_url.port().unwrap();
        quicsrc.set_property("address", address.to_string());
        quicsrc.set_property("port", port as u32);

        quicsrc.set_property("server-name", DEFAULT_SERVER_NAME);
        quicsrc.set_property("bind-address", DEFAULT_BIND_ADDR);
        quicsrc.set_property("bind-port", DEFAULT_BIND_PORT as u32);
        quicsrc.set_property_from_str("role", "client");

        let alpns = vec![DEFAULT_MOQ_ALPN.to_string()];
        let alpn_protocols = gst::Array::new(alpns).to_value();
        quicsrc.set_property("alpn-protocols", &alpn_protocols);
    } else {
        quicsrc.set_property("url", relay_url.to_string());
        demux.set_property("url", relay_url.to_string());
    };

    quicsrc.set_property("secure-connection", false);

    pipeline.add_many([&quicsrc, &demux]).unwrap();

    quicsrc.link(&demux).unwrap();

    let pipeline_weak = pipeline.downgrade();
    demux.connect("pad-added", false, move |args| {
        let pipeline = match pipeline_weak.upgrade() {
            Some(self_) => self_,
            None => return None,
        };

        let pad = args[1]
            .get::<gst::Pad>()
            .expect("Second argument to demux pad-added must be pad");
        gst::info!(CAT, "MoQ demuxer pad {} added", pad.name());

        let bin = sink_bin(&pipeline, pad.name().to_string());

        pipeline.add(&bin).unwrap();

        bin.sync_state_with_parent().unwrap();

        let sinkpad = bin.static_pad("sink").unwrap();
        pad.link(&sinkpad).unwrap();

        pipeline.debug_to_dot_file_with_ts(gst::DebugGraphDetails::all(), "demux-pad-added");

        None
    });

    let bus = pipeline.bus().unwrap();
    let l_clone = main_loop.clone();
    let _bus_watch = bus
        .add_watch({
            let pipeline_weak = pipeline.downgrade();
            move |_, msg| {
                let pipeline = match pipeline_weak.upgrade() {
                    Some(pipeline) => pipeline,
                    None => return glib::ControlFlow::Break,
                };
                use gst::MessageView;

                match msg.view() {
                    MessageView::Eos(..) => {
                        gst::info!(CAT, "End of stream");
                        l_clone.quit();
                        return glib::ControlFlow::Break;
                    }
                    MessageView::Error(err) => {
                        gst::error!(
                            CAT,
                            "Error from {:?}: {} ({:?})",
                            err.src().map(|s| s.path_string()),
                            err.error(),
                            err.debug()
                        );
                        l_clone.quit();
                        return glib::ControlFlow::Break;
                    }
                    MessageView::StateChanged(state) => {
                        if state
                            .src()
                            .map(|s| s == pipeline.upcast_ref::<gst::Object>())
                            .unwrap_or(false)
                        {
                            gst::info!(
                                CAT,
                                "Pipeline state changed from {:?} to {:?}",
                                state.old(),
                                state.current()
                            );

                            pipeline.debug_to_dot_file_with_ts(
                                gst::DebugGraphDetails::all(),
                                format!(
                                    "moq-subscriber-{:?}-to-{:?}",
                                    state.old(),
                                    state.current()
                                ),
                            );
                        }
                    }
                    _ => (),
                }
                glib::ControlFlow::Continue
            }
        })
        .unwrap();

    ctrlc::set_handler({
        let pipeline_weak = pipeline.downgrade();
        move || {
            gst::info!(CAT, "Received interrupt, stopping pipeline...");
            let pipeline = pipeline_weak.upgrade().unwrap();
            pipeline.debug_to_dot_file_with_ts(
                gst::DebugGraphDetails::all(),
                "moq-subscriber-quitting",
            );
            pipeline.send_event(gst::event::Eos::new());
        }
    })
    .unwrap();

    let weak_pipeline = pipeline.downgrade();
    glib::timeout_add_seconds_once(5, move || {
        let pipeline = match weak_pipeline.upgrade() {
            Some(pipeline) => pipeline,
            None => return,
        };

        pipeline.debug_to_dot_file_with_ts(gst::DebugGraphDetails::all(), "moq-subscriber");
    });

    let _ = pipeline.set_state(gst::State::Playing);

    main_loop.run();

    pipeline.set_state(gst::State::Null).unwrap();
}
