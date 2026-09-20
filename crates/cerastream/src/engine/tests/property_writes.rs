use super::*;
use crate::engine::Engine;
use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use cerastream_ipc::{
    messages::{SetBitrateParams, StartParams, SwitchInputParams},
    EngineControl,
};
use gst::glib;

mod imp {
    use super::*;
    use gst::subclass::prelude::*;

    #[derive(Default)]
    pub struct ReadOnlySwitch;

    #[glib::object_subclass]
    impl ObjectSubclass for ReadOnlySwitch {
        const NAME: &'static str = "CerastreamReadOnlySwitchTest";
        type Type = super::ReadOnlySwitch;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for ReadOnlySwitch {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> = std::sync::OnceLock::new();
            PROPS.get_or_init(|| {
                vec![glib::ParamSpecObject::builder::<gst::Pad>("active-pad")
                    .read_only()
                    .build()]
            })
        }

        fn property(&self, _id: usize, _pspec: &glib::ParamSpec) -> glib::Value {
            None::<gst::Pad>.to_value()
        }
    }
    impl GstObjectImpl for ReadOnlySwitch {}
    impl ElementImpl for ReadOnlySwitch {}
}

glib::wrapper! {
    pub struct ReadOnlySwitch(ObjectSubclass<imp::ReadOnlySwitch>)
        @extends gst::Element, gst::Object;
}

fn session_engine() -> Engine {
    gst::init().unwrap();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let params: StartParams = serde_json::from_value(serde_json::json!({
        "pipeline": "test", "srt": {"host": "127.0.0.1", "port": 9000, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "adaptive"},
        "video_passthrough": "off", "audio": {"mode": "none"}
    }))
    .unwrap();
    let session = engine.build_session(&params).unwrap();
    engine.inner.lock().session = Some(session);
    engine
}

#[test]
fn encoder_bitrate_write_propagates_read_only_rejection() {
    // Given a real uint property whose plugin exposes it as read-only,
    gst::init().unwrap();
    let element = gst::ElementFactory::make("queue")
        .name("readonly-encoder")
        .build()
        .unwrap();
    let before = element.property::<u32>("current-level-buffers");
    // When the HAL-selected runtime property is written,
    let error = set_encoder_bitrate(
        &element,
        "current-level-buffers",
        BitrateUnit::KilobitsPerSecond,
        4000,
    )
    .unwrap_err();
    // Then the engine returns its established typed error without changing the value.
    assert!(matches!(&error, EngineError::Internal(message)
        if message.contains("readonly-encoder") && message.contains("current-level-buffers") && message.contains("read-only")));
    assert_eq!(element.property::<u32>("current-level-buffers"), before);
}

#[test]
fn encoder_bitrate_write_keeps_the_hal_unit_scaling() {
    // Given two writable software encoders,
    gst::init().unwrap();
    let kbps = gst::ElementFactory::make("x264enc").build().unwrap();
    let bps = gst::ElementFactory::make("x264enc").build().unwrap();
    // When the caller supplies each of the HAL unit contracts,
    set_encoder_bitrate(&kbps, "bitrate", BitrateUnit::KilobitsPerSecond, 5).unwrap();
    set_encoder_bitrate(&bps, "bitrate", BitrateUnit::BitsPerSecond, 5).unwrap();
    // Then the existing numerical conversion is unchanged.
    assert_eq!(kbps.property::<u32>("bitrate"), 5);
    assert_eq!(bps.property::<u32>("bitrate"), 5000);
}

#[tokio::test]
async fn refused_bitrate_rpc_keeps_live_bounds_unchanged() {
    // Given a built session whose runtime bitrate property is read-only,
    let engine = session_engine();
    let before = {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.encoder = Some(gst::ElementFactory::make("queue").build().unwrap());
        session.bitrate_property = "current-level-buffers";
        session.bounds.get()
    };
    // When the real engine control entrypoint tries to apply a new ceiling,
    let result = engine
        .set_bitrate(SetBitrateParams { max_bitrate: 4000 })
        .await;
    // Then it refuses and does not commit the new bounds.
    assert!(matches!(result, Err(EngineError::Internal(message)) if message.contains("read-only")));
    assert_eq!(
        engine.inner.lock().session.as_ref().unwrap().bounds.get(),
        before
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn refused_switch_rpc_preserves_selection_fsm_and_metrics() {
    // Given real linked session legs feeding a switch with read-only active-pad,
    let engine = session_engine();
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let switch: gst::Element = glib::Object::new::<ReadOnlySwitch>().upcast();
        session.pipeline.add(&switch).unwrap();
        for leg in &mut session.legs {
            let peer = leg.sink_pad.peer().unwrap();
            peer.unlink(&leg.sink_pad).unwrap();
            let pad = gst::Pad::builder(gst::PadDirection::Sink)
                .name(&leg.id)
                .build();
            switch.add_pad(&pad).unwrap();
            peer.link(&pad).unwrap();
            leg.sink_pad = pad;
        }
        session.switch = Some(switch);
    }
    // When the real switch-input handler targets the standby source,
    let result = engine
        .switch_input(SwitchInputParams {
            input_id: "b".into(),
            mode: Default::default(),
        })
        .await;
    // Then neither the FSM, active report nor pending success metrics are committed.
    assert!(
        matches!(result, Err(EngineError::Internal(message)) if message.contains("read-only") && message.contains("active-pad"))
    );
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.active, "a");
        assert_eq!(session.switch_engine.active(), Some("a"));
        assert!(session.metrics.lock().pending.is_none());
    }
    engine.shutdown().await;
}

#[tokio::test]
async fn refused_start_reassert_is_reported_not_panicked() {
    // Given the F1 start-time re-assert facing a switch with read-only active-pad,
    let engine = session_engine();
    let result = {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let switch: gst::Element = glib::Object::new::<ReadOnlySwitch>().upcast();
        session.pipeline.add(&switch).unwrap();
        for leg in &mut session.legs {
            let peer = leg.sink_pad.peer().unwrap();
            peer.unlink(&leg.sink_pad).unwrap();
            let pad = gst::Pad::builder(gst::PadDirection::Sink)
                .name(&leg.id)
                .build();
            switch.add_pad(&pad).unwrap();
            peer.link(&pad).unwrap();
            leg.sink_pad = pad;
        }
        session.switch = Some(switch);
        // When the start path re-asserts the resolved leg,
        session.reassert_active_pad()
    };
    // Then it returns the established typed rejection instead of panicking.
    assert!(
        matches!(result, Err(EngineError::Internal(message)) if message.contains("read-only") && message.contains("active-pad"))
    );
    engine.shutdown().await;
}
