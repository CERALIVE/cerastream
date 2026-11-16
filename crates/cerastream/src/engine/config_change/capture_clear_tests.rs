//! Pure planning tests: NULL-state objects only, no session start or teardown.
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::config::Config;
use cerastream_core::sources::{CapsSummary, DiscoveredDevice, PlatformHints, UsbIdentity};
use cerastream_hal::HardwareKind;
use cerastream_ipc::messages::{ChangeConfigParams, StartParams};
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

use crate::engine::change_policy::merge_delta;
use crate::engine::{Engine, Leg, Session};

struct UnusedTransport;
impl Transport for UnusedTransport {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        panic!("planning must not start a transport")
    }
    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        panic!("planning must not send media")
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        panic!("planning must not query transport stats")
    }
    fn stop(&self) {
        panic!("planning must not tear down a transport")
    }
}

fn camera(id: &str) -> DiscoveredDevice {
    let mut device = DiscoveredDevice::video(id, id);
    device.caps_summary = CapsSummary {
        media_types: vec!["video/x-h264".into(), "image/jpeg".into()],
        ..Default::default()
    };
    device.hardware_serial = Some(id.into());
    device.platform_hints = PlatformHints {
        vendor_id: Some("0x2ca3".into()),
        product_id: Some("0x0023".into()),
        ..Default::default()
    };
    device
}

fn params(mode: Option<&str>) -> StartParams {
    serde_json::from_value(serde_json::json!({
        "pipeline":"libuvch264", "input_id":"camera-a", "input_mode":mode,
        "srt":{"host":"127.0.0.1","port":9000,"latency_ms":2000},
        "bitrate":{"min_bitrate":500,"max_bitrate":6000}
    }))
    .unwrap()
}

fn engine_holding(
    current: StartParams,
    held: DiscoveredDevice,
    present: Vec<DiscoveredDevice>,
) -> Engine {
    gstreamer::init().expect("GStreamer initializes");
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let now = Instant::now();
    {
        let registry = engine.device_registry();
        let mut registry = registry.lock().unwrap();
        for device in present {
            registry.observe_added(device, now);
        }
        registry.flush(now + Duration::from_secs(1));
    }
    let mut session = Session::fake(Arc::new(UnusedTransport));
    session.legs.push(Leg {
        id: held.id.clone(),
        sink_pad: gstreamer::Pad::builder(gstreamer::PadDirection::Sink).build(),
        elements: vec![],
        is_capture: true,
        held_device: Some(Box::new(held)),
        source_mode: None,
    });
    let mut inner = engine.inner.lock();
    inner.session = Some(session);
    inner.current_params = Some(current);
    drop(inner);
    engine
}

#[test]
fn default_clear_uses_the_held_destination_identity_even_without_a_registry_node() {
    for (current_mode, destination) in [
        (Some("uvc_h264"), "camera-a"),
        (None, "camera-a"),
        (Some("mjpeg"), "camera-b"),
    ] {
        let current = params(current_mode);
        let engine = engine_holding(current.clone(), camera(destination), vec![]);
        let delta: ChangeConfigParams = serde_json::from_value(serde_json::json!({
            "pipeline":"usb_mjpeg","input_id":destination,"input_mode":null
        }))
        .unwrap();
        let merged = merge_delta(&current, &delta);

        assert_eq!(
            engine.pending_mode_barrier(&merged),
            Some(UsbIdentity {
                vendor_id: Some("2ca3".into()),
                product_id: Some("0023".into()),
                serial: Some(destination.into()),
            }),
            "mode={current_mode:?}, destination={destination}"
        );
    }
}

#[test]
fn an_unheld_destination_does_not_borrow_another_cameras_release_barrier() {
    let current = params(Some("uvc_h264"));
    let engine = engine_holding(
        current.clone(),
        camera("camera-a"),
        vec![camera("camera-b")],
    );
    let delta: ChangeConfigParams = serde_json::from_str(
        r#"{"pipeline":"usb_mjpeg","input_id":"camera-b","input_mode":"mjpeg"}"#,
    )
    .unwrap();

    assert_eq!(
        engine.pending_mode_barrier(&merge_delta(&current, &delta)),
        None
    );
}

#[test]
fn libuvc_defaults_and_non_capture_destinations_need_no_v4l2_barrier() {
    let current = params(Some("uvc_h264"));
    let engine = engine_holding(current.clone(), camera("camera-a"), vec![]);
    for wire in [
        r#"{"pipeline":"libuvch264","input_mode":null}"#,
        r#"{"pipeline":"test","input_id":null,"input_mode":null}"#,
        r#"{"pipeline":"rtmp","input_id":null,"input_mode":null}"#,
        r#"{"pipeline":"srt","input_id":null,"input_mode":null}"#,
    ] {
        let delta: ChangeConfigParams = serde_json::from_str(wire).unwrap();
        assert_eq!(
            engine.pending_mode_barrier(&merge_delta(&current, &delta)),
            None,
            "{wire}"
        );
    }
}

#[test]
fn the_running_engine_advertises_the_clear_contract_independently_of_device_support() {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let caps = engine
        .capabilities_with_composition_for_test(false)
        .unwrap();
    assert!(caps
        .features
        .unwrap()
        .iter()
        .any(|f| f == "capture-selection-clear"));
}
