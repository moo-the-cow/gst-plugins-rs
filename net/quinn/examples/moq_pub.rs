use clap::Parser;
use gst::glib;
use gst::prelude::*;
use std::sync::LazyLock;
use url::Url;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "gst-moq-pub",
        gst::DebugColorFlags::empty(),
        Some("gst-moq-pub"),
    )
});

static DEFAULT_MOQ_ALPN: &str = "moq-00";
static DEFAULT_MOQ_SCHEME_HTTPS: &str = "https";
static DEFAULT_MOQ_SCHEME: &str = "moqt";
static DEFAULT_MOQ_RELAY_ADDR: &str = "127.0.0.1";
static DEFAULT_MOQ_RELAY_PORT: u16 = 4443;

static DEFAULT_SERVER_NAME: &str = "localhost";
static DEFAULT_MOQ_NAMESPACE: &str = "bbb";

/// MoQ video publisher example that publishes from a file source
#[derive(Parser, Debug)]
#[command(name = "gst-moq-pub")]
#[command(version = "0.1")]
#[command(about = "Code for testing Media over QUIC", long_about = None)]
struct Cli {
    /// Source file path
    #[arg(short, long)]
    source: String,

    /// Fragment duration in milliseconds
    #[arg(short, long, default_value_t = 2000)]
    fragment_duration: u64,

    /// Skip audio from source file
    #[arg(long, default_value_t = false)]
    no_audio: bool,

    #[clap(long, short, action, default_value_t = false)]
    webtransport: bool,
}

fn setup_publisher_pipeline(
    pipeline: &gst::Pipeline,
    moqmux: &gst::Element,
    moqsink: &gst::Element,
    source_path: &str,
    no_audio: bool,
) {
    let filesrc = gst::ElementFactory::make("filesrc")
        .property("location", source_path)
        .build()
        .unwrap();
    let decodebin = gst::ElementFactory::make("decodebin").build().unwrap();

    pipeline.add_many([&filesrc, &decodebin]).unwrap();
    gst::Element::link_many([&filesrc, &decodebin]).unwrap();

    let videoconvert = gst::ElementFactory::make("videoconvert").build().unwrap();
    let videorate = gst::ElementFactory::make("videorate").build().unwrap();
    let videoenc = gst::ElementFactory::make("x264enc")
        .property("bframes", 0u32)
        .property("key-int-max", 50u32)
        .property_from_str("tune", "zerolatency")
        .build()
        .unwrap();
    let videoparser = gst::ElementFactory::make("h264parse")
        .property("config-interval", -1)
        .build()
        .unwrap();
    let h264_capsfilter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-h264")
                .field("profile", "main")
                .field("framerate", gst::Fraction::new(25, 1))
                .build(),
        )
        .build()
        .unwrap();

    pipeline
        .add_many([
            &videoconvert,
            &videorate,
            &videoenc,
            &videoparser,
            &h264_capsfilter,
            moqmux,
            moqsink,
        ])
        .unwrap();

    gst::Element::link_many([
        &videoconvert,
        &videorate,
        &videoenc,
        &videoparser,
        &h264_capsfilter,
    ])
    .unwrap();
    moqmux.link(moqsink).unwrap();

    let video_pad = moqmux.request_pad_simple("sink_%u").unwrap();
    let video_settings = gst::Structure::builder("video-rendition")
        .field("track-name", "video")
        .field("priority", 127u8)
        .build();
    video_pad.set_property("track-settings", &video_settings);

    let video_src_pad = h264_capsfilter.static_pad("src").unwrap();
    video_src_pad.link(&video_pad).unwrap();

    let audio_elements: Option<(gst::Element, gst::Element, gst::Element, gst::Element)> =
        if !no_audio {
            let audioconvert = gst::ElementFactory::make("audioconvert").build().unwrap();
            let audioresample = gst::ElementFactory::make("audioresample").build().unwrap();
            let audioenc = gst::ElementFactory::make("avenc_aac").build().unwrap();
            let audio_capsfilter = gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("audio/mpeg")
                        .field("mpegversion", 4i32)
                        .build(),
                )
                .build()
                .unwrap();

            pipeline
                .add_many([&audioconvert, &audioresample, &audioenc, &audio_capsfilter])
                .unwrap();
            gst::Element::link_many([&audioconvert, &audioresample, &audioenc, &audio_capsfilter])
                .unwrap();

            let audio_pad = moqmux.request_pad_simple("sink_%u").unwrap();
            let audio_settings = gst::Structure::builder("audio-rendition")
                .field("track-name", "audio")
                .field("priority", 100u8)
                .build();
            audio_pad.set_property("track-settings", &audio_settings);

            let audio_src_pad = audio_capsfilter.static_pad("src").unwrap();
            audio_src_pad.link(&audio_pad).unwrap();

            Some((audioconvert, audioresample, audioenc, audio_capsfilter))
        } else {
            None
        };

    decodebin.connect_pad_added(move |_, src_pad| {
        gst::info!(CAT, "{} added on decodebin", src_pad.name());

        let caps = src_pad.current_caps().unwrap();
        let str_caps = caps.structure(0).unwrap();
        let media_type = str_caps.name();

        match media_type.as_str() {
            "video/x-raw" => {
                let sink_pad = videoconvert.static_pad("sink").unwrap();
                if let Err(err) = src_pad.link(&sink_pad) {
                    gst::error!(CAT, "Failed to link video pad {err:?}");
                }
            }
            "audio/x-raw" => {
                if !no_audio {
                    if let Some((audioconvert, _, _, _)) = &audio_elements {
                        let sink_pad = audioconvert.static_pad("sink").unwrap();
                        if let Err(err) = src_pad.link(&sink_pad) {
                            gst::error!(CAT, "Failed to link audio pad {err:?}");
                        }
                    }
                }
            }
            _ => {
                gst::error!(CAT, "Unknown pad type: {media_type}");
            }
        }
    });
}

fn main() {
    let cli = Cli::parse();

    gst::init().unwrap();

    let pipeline = gst::Pipeline::new();
    let context = glib::MainContext::default();
    let main_loop = glib::MainLoop::new(Some(&context), false);

    let moq_scheme = if cli.webtransport {
        DEFAULT_MOQ_SCHEME_HTTPS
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
    let relay_address = relay_url.host().unwrap();
    let relay_port = relay_url.port().unwrap();

    let moqmux = gst::ElementFactory::make("moqmux")
        .property("url", relay_url.as_str())
        .property("namespace", DEFAULT_MOQ_NAMESPACE)
        .property("fragment-duration", cli.fragment_duration.mseconds())
        .property("chunk-duration", 40.mseconds()) // 25fps thus 40ms per frame
        .build()
        .unwrap();

    let sink = if !cli.webtransport {
        let alpns = vec![DEFAULT_MOQ_ALPN.to_string()];
        let alpn_protocols = gst::Array::new(alpns).to_value();

        gst::ElementFactory::make("quinnquicsink")
            .name("moq-sink")
            .property("address", relay_address.to_string())
            .property("port", relay_port as u32)
            .property("server-name", DEFAULT_SERVER_NAME)
            .property("alpn-protocols", &alpn_protocols)
            .property_from_str("role", "client")
            .property("secure-connection", false)
            .build()
            .unwrap()
    } else {
        gst::ElementFactory::make("quinnwtserversink")
            .name("moq-sink")
            .property("url", relay_url.to_string())
            .property("server-name", DEFAULT_SERVER_NAME)
            .property("secure-connection", false)
            .property_from_str("role", "client")
            .build()
            .unwrap()
    };

    setup_publisher_pipeline(&pipeline, &moqmux, &sink, &cli.source, cli.no_audio);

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
                                format!("moq-publisher-{:?}-to-{:?}", state.old(), state.current()),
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
        let main_loop = main_loop.clone();
        let pipeline_weak = pipeline.downgrade();

        move || {
            gst::info!(CAT, "Received interrupt, stopping pipeline...");
            let pipeline = pipeline_weak.upgrade().unwrap();
            pipeline
                .debug_to_dot_file_with_ts(gst::DebugGraphDetails::all(), "moq-publisher-quitting");

            pipeline.send_event(gst::event::Eos::new());
            main_loop.quit();
        }
    })
    .unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();

    let weak_pipeline = pipeline.downgrade();
    glib::timeout_add_seconds_once(5, move || {
        let pipeline = match weak_pipeline.upgrade() {
            Some(pipeline) => pipeline,
            None => return,
        };

        pipeline.debug_to_dot_file_with_ts(gst::DebugGraphDetails::all(), "moq-publisher");
    });

    main_loop.run();

    pipeline.set_state(gst::State::Null).unwrap();
}
