use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::config::Config;
use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, LegNormalization, Overrides, PlatformProfile, Resolution, Role,
    SourceKind, VideoCodec,
};
use cerastream_core::sources::{
    CapsEntry, CapsSummary, DeviceRegistry, DiscoveredDevice, DvProbe, InputKind, NullSink,
    PlatformHints, SourceSpec, SRT_INGEST_DEFAULT_PORT,
};
use cerastream_hal::{DecoderCodec, HardwareKind};
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{AudioConfig, CaptureCap, CaptureDeviceKind, MediaClass};

use crate::engine::devices::{map_devices_with, no_deliverable_verdict};

use super::capture::resolve::{requested_capture_mode, resolve_input_kind_in_mode};
use super::capture::{capture_leg_spec, CaptureLegBuild};
use super::{
    auto_input_kind, build_encode_tail_spec, capture_family_from_caps, capture_input_codec_token,
    capture_intent_from_pipeline, capture_video_devices, device_capture_kind, explicit_input_kind,
    input_kind_decoder_codec, install_predecode_codec_sniffer, leg_output_caps, make,
    network_embedded_audio_enabled, network_input_codec_token, network_leg,
    network_source_elements, resolve_input_kind, resolve_network_audio_branch, CaptureFamily,
    CaptureIntent, Engine, NetworkCodecCell,
};

fn caps_with(media: &[&str]) -> CapsSummary {
    let entries: Vec<CapsEntry> = media
        .iter()
        .map(|m| CapsEntry::new(m).dims(1920, 1080).framerate("30/1"))
        .collect();
    CapsSummary::from_entries(&entries)
}

fn video(name: &str, path: &str, media: &[&str]) -> DiscoveredDevice {
    DiscoveredDevice::video(name, path).with_caps(caps_with(media))
}

fn registry_with_all(devices: Vec<DiscoveredDevice>) -> DeviceRegistry {
    let mut r = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = Instant::now();
    for d in devices {
        r.observe_added(d, now);
    }
    r.flush(now);
    r
}

#[test]
fn format_matrix_prefers_uvc_h265_then_h264_then_mjpeg_then_raw() {
    use CaptureFamily::{Mjpeg, Raw, UvcH264, UvcH265};
    let cases: &[(&[&str], Option<CaptureFamily>)] = &[
        (
            &["video/x-h265", "video/x-h264", "image/jpeg", "video/x-raw"],
            Some(UvcH265),
        ),
        (
            &["video/x-h264", "image/jpeg", "video/x-raw"],
            Some(UvcH264),
        ),
        (&["image/jpeg", "video/x-raw"], Some(Mjpeg)),
        (&["video/x-h265", "video/x-raw"], Some(UvcH265)),
        (&["video/x-h264"], Some(UvcH264)),
        (&["image/jpeg"], Some(Mjpeg)),
        (&["video/x-raw"], Some(Raw)),
        (&[], None),
        (&["audio/x-raw"], None),
    ];
    for (media, want) in cases {
        assert_eq!(
            capture_family_from_caps(&caps_with(media)),
            *want,
            "{media:?}"
        );
    }
}

#[test]
fn explicit_pipeline_id_overrides_auto_format_resolution() {
    // A dual-codec libuvch264 camera: both compressed codecs advertised.
    let device = video(
        "USB Capture",
        "/dev/video0",
        &["video/x-h264", "video/x-h265", "image/jpeg", "video/x-raw"],
    );
    let ovr = Overrides::default();

    // Auto + H.265 output codec-matches to the H.265 capture (layer A).
    let auto = auto_input_kind(&device, &ovr, VideoCodec::H265).expect("auto resolves");
    assert!(
        matches!(auto, InputKind::UvcH265 { .. }),
        "auto codec-matches H.265 output: {auto:?}"
    );

    let forced =
        explicit_input_kind(SourceKind::UsbMjpeg, &device, &ovr, VideoCodec::H264).expect("mjpeg");
    assert!(
        matches!(forced, InputKind::Mjpeg { .. }),
        "explicit usb_mjpeg id overrides the caps-preferred family: {forced:?}"
    );

    // Explicit libuvch264 + H.264 output codec-matches to the H.264 capture.
    let via_intent = resolve_input_kind(
        CaptureIntent::Explicit(SourceKind::LibuvcH264),
        &device,
        &ovr,
        VideoCodec::H264,
    )
    .expect("explicit via intent");
    assert!(
        matches!(via_intent, InputKind::UvcH264 { .. }),
        "{via_intent:?}"
    );
}

#[test]
fn explicit_mjpeg_applies_only_to_selected_device_in_mixed_registry() {
    gstreamer::init().expect("GStreamer initializes for capture graph construction");
    let selected = "/dev/video1";
    let raw = video("Onboard Raw", "/dev/video0", &["video/x-raw"]);
    let mjpeg = video("RØDE Capture", selected, &["image/jpeg"]);
    let overrides = Overrides::default();
    let out_caps = leg_output_caps(&overrides, HardwareKind::Generic);
    let build = CaptureLegBuild {
        out_caps: &out_caps,
        intent: CaptureIntent::Explicit(SourceKind::UsbMjpeg),
        selected: Some(selected),
        overrides: &overrides,
        platform: HardwareKind::Generic,
        video: VideoCodec::H264,
        input_mode: None,
    };

    for devices in [vec![raw.clone(), mjpeg.clone()], vec![mjpeg, raw]] {
        let registry = registry_with_all(devices);
        let registered = capture_video_devices(&registry);
        let raw_spec = capture_leg_spec(
            &build,
            registered
                .iter()
                .find(|device| device.id == "/dev/video0")
                .expect("raw fallback is registered"),
        )
        .expect("raw fallback builds from its own caps");
        let selected_spec = capture_leg_spec(
            &build,
            registered
                .iter()
                .find(|device| device.id == selected)
                .expect("selected MJPEG device is registered"),
        )
        .expect("selected explicit MJPEG leg builds");

        assert!(
            raw_spec
                .elements
                .iter()
                .flat_map(|element| element.props.iter().map(|(_, value)| value))
                .all(|value| !value.contains("image/jpeg")),
            "non-selected raw fallback must not inherit the selected device's MJPEG caps"
        );
        assert!(
            selected_spec
                .elements
                .iter()
                .flat_map(|element| element.props.iter().map(|(_, value)| value))
                .any(|value| value.contains("image/jpeg")),
            "selected device must retain explicit MJPEG semantics"
        );
    }
}

#[test]
fn auto_input_kind_typed_errors_without_usable_video_caps() {
    let device = video("Cam", "/dev/video0", &["audio/x-raw"]);
    assert!(matches!(
        auto_input_kind(&device, &Overrides::default(), VideoCodec::H264),
        Err(EngineError::ParamsInvalid(_))
    ));
}

#[test]
fn capture_intent_maps_test_auto_explicit_and_rejects_garbage() {
    for alias in ["", "test", "test_pattern", "generic_test_pattern"] {
        assert_eq!(
            capture_intent_from_pipeline(alias).unwrap(),
            CaptureIntent::TestPattern,
            "{alias}"
        );
    }
    for alias in ["usb", "auto"] {
        assert_eq!(
            capture_intent_from_pipeline(alias).unwrap(),
            CaptureIntent::Auto,
            "{alias}"
        );
    }
    assert_eq!(
        capture_intent_from_pipeline("usb_mjpeg").unwrap(),
        CaptureIntent::Explicit(SourceKind::UsbMjpeg)
    );
    assert_eq!(
        capture_intent_from_pipeline("libuvc_h264").unwrap(),
        CaptureIntent::Explicit(SourceKind::LibuvcH264)
    );
    assert!(matches!(
        capture_intent_from_pipeline("totally-bogus-id"),
        Err(EngineError::ParamsInvalid(_))
    ));
}

#[test]
fn decoder_codec_maps_compressed_families_only() {
    let h264 = InputKind::UvcH264 {
        index: None,
        resolution: None,
        framerate: None,
        profile_high: false,
    };
    let h265 = InputKind::UvcH265 {
        index: None,
        resolution: None,
        framerate: None,
    };
    let mjpeg = InputKind::Mjpeg {
        device: None,
        resolution: None,
        framerate: None,
    };
    assert_eq!(input_kind_decoder_codec(&h264), Some(DecoderCodec::H264));
    assert_eq!(input_kind_decoder_codec(&h265), Some(DecoderCodec::H265));
    assert_eq!(input_kind_decoder_codec(&mjpeg), Some(DecoderCodec::Mjpeg));
    assert_eq!(
        input_kind_decoder_codec(&InputKind::Camlink { device: None }),
        None
    );
    assert_eq!(
        input_kind_decoder_codec(&InputKind::HdmiV4l2 {
            device: "/dev/hdmirx".into()
        }),
        None
    );
}

// T3: the compressed-capture leg reports its incoming codec from the static
// input-kind mapping; a raw capture (Camlink/HDMI) reports none.
#[test]
fn capture_input_codec_token_maps_compressed_and_absent_for_raw() {
    let h264 = InputKind::UvcH264 {
        index: None,
        resolution: None,
        framerate: None,
        profile_high: false,
    };
    let h265 = InputKind::UvcH265 {
        index: None,
        resolution: None,
        framerate: None,
    };
    let mjpeg = InputKind::Mjpeg {
        device: None,
        resolution: None,
        framerate: None,
    };
    assert_eq!(capture_input_codec_token(&h264).as_deref(), Some("h264"));
    assert_eq!(capture_input_codec_token(&h265).as_deref(), Some("h265"));
    assert_eq!(capture_input_codec_token(&mjpeg).as_deref(), Some("mjpeg"));
    assert_eq!(
        capture_input_codec_token(&InputKind::Camlink { device: None }),
        None
    );
    assert_eq!(
        capture_input_codec_token(&InputKind::HdmiV4l2 {
            device: "/dev/hdmirx".into()
        }),
        None
    );
}

// T3: the network pre-decode token maps encoded media types to a clean codec
// token and REJECTS raw/container caps — so a decoded raw pad is never mistaken
// for a codec (the SRT trap).
#[test]
fn network_input_codec_token_maps_encoded_and_rejects_raw() {
    use std::str::FromStr;
    if gstreamer::init().is_err() {
        eprintln!("SKIP network_input_codec_token: gst init failed");
        return;
    }
    let cases: &[(&str, Option<&str>)] = &[
        ("video/x-h264", Some("h264")),
        ("video/x-h265", Some("h265")),
        ("image/jpeg", Some("mjpeg")),
        ("video/mjpeg", Some("mjpeg")),
        ("video/x-raw", None),
        ("audio/x-raw", None),
        ("video/mpegts", None),
    ];
    for (caps_str, expected) in cases {
        let caps = gstreamer::Caps::from_str(caps_str).expect("caps parse");
        assert_eq!(
            network_input_codec_token(&caps).as_deref(),
            *expected,
            "{caps_str}"
        );
    }
}

// T3 crux: the SRT leg is `srtsrc -> decodebin`, whose pad-added exposes only
// DECODED pads. This proves the pre-decode `autoplug-continue` sniffer captures
// the encoded token for BOTH codecs (a hardcoded token would fail one case) and
// never resolves on a raw pad.
#[test]
fn srt_predecode_sniffer_captures_both_codecs_not_raw() {
    use std::str::FromStr;

    use cerastream_ipc::events::ActiveEncode;
    use gstreamer::prelude::*;

    if gstreamer::init().is_err() {
        eprintln!("SKIP srt_predecode_sniffer: gst init failed");
        return;
    }
    for f in ["srtsrc", "decodebin", "identity"] {
        if gstreamer::ElementFactory::find(f).is_none() {
            eprintln!("SKIP srt_predecode_sniffer: '{f}' unavailable");
            return;
        }
    }

    let base_encode = ActiveEncode {
        codec: "h264".to_string(),
        resolution: "1920x1080".to_string(),
        framerate: 30.0,
        active_input: Some("srt".to_string()),
        decoder: None,
        input_codec: None,
        passthrough: Some(false),
        gop_probe_outcome: Some("skipped".to_string()),
        gop_probe_ms: None,
        frames_emitted: None,
        pipeline_playing: None,
    };

    let emit = |caps_str: &str| -> Option<String> {
        let (_src, demux) = network_source_elements(&InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        })
        .expect("srt ingest elements");
        assert_eq!(demux.factory().expect("factory").name(), "decodebin");
        let slot = Arc::new(parking_lot::Mutex::new(None));
        let cell = Arc::new(NetworkCodecCell::new(
            Arc::clone(&slot),
            None,
            None,
            String::new(),
            base_encode.clone(),
            None,
        ));
        install_predecode_codec_sniffer(&demux, &cell);
        let dummy = make("identity").expect("identity element");
        let pad = dummy.static_pad("src").expect("identity src pad");
        let caps = gstreamer::Caps::from_str(caps_str).expect("caps parse");
        let _cont: bool = demux.emit_by_name("autoplug-continue", &[&pad, &caps]);
        let token = slot.lock().clone();
        token
    };

    assert_eq!(
        emit("video/x-h264").as_deref(),
        Some("h264"),
        "SRT H.264 resolves pre-decode"
    );
    assert_eq!(
        emit("video/x-h265").as_deref(),
        Some("h265"),
        "SRT H.265 resolves pre-decode"
    );
    assert_eq!(
        emit("video/x-raw"),
        None,
        "a decoded raw pad must never resolve input_codec"
    );
}

#[test]
fn device_kind_classifies_by_caps_and_driver_never_the_name() {
    assert_eq!(
        device_capture_kind(&video("Cam", "/dev/video0", &["video/x-h265"])),
        CaptureDeviceKind::UvcH265
    );
    assert_eq!(
        device_capture_kind(&video("Cam", "/dev/video0", &["video/x-h264"])),
        CaptureDeviceKind::UvcH264
    );
    assert_eq!(
        device_capture_kind(&video("Cam", "/dev/video0", &["image/jpeg"])),
        CaptureDeviceKind::Mjpeg
    );

    // A USB "HDMI to USB-C" dongle delivering raw: HDMI is in the NAME but with
    // no hdmirx kernel driver it must be classified USB (Camlink), not HDMI.
    let rode = video("RODE HDMI to USB-C", "/dev/video0", &["video/x-raw"]);
    assert_eq!(device_capture_kind(&rode), CaptureDeviceKind::Camlink);

    // A real HDMI-RX capture is identified by its kernel driver.
    let hdmi = video("HDMI Capture", "/dev/video0", &["video/x-raw"]).with_hints(PlatformHints {
        driver: Some("rk_hdmirx".into()),
        ..Default::default()
    });
    assert_eq!(device_capture_kind(&hdmi), CaptureDeviceKind::Hdmi);

    assert_eq!(
        device_capture_kind(&DiscoveredDevice::audio("Mic", "hw:1")),
        CaptureDeviceKind::Audio
    );
}

#[tokio::test]
async fn list_devices_ids_are_all_accepted_switch_input_targets() {
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let devices = vec![
        video("Cam H264", "/dev/video0", &["video/x-h264"]),
        video("Cam MJPEG", "/dev/video2", &["image/jpeg"]),
        video("Cam Raw", "/dev/video4", &["video/x-raw"]),
        DiscoveredDevice::audio("Mic", "hw:1"),
    ];
    *engine.device_registry.lock().unwrap() = registry_with_all(devices);

    let listed = engine.list_devices(None).await.expect("list-devices ok");

    // The switch-input / start.input_id targets a real-capture session accepts:
    // every discovered video device id, plus the built-in test-pattern legs.
    let mut accepted: std::collections::HashSet<String> =
        capture_video_devices(&engine.device_registry.lock().unwrap())
            .iter()
            .map(|d| d.id.clone())
            .collect();
    accepted.insert("a".to_string());
    accepted.insert("b".to_string());

    let video_ids: Vec<String> = listed
        .devices
        .iter()
        .filter(|d| d.media_class == MediaClass::Video)
        .map(|d| d.input_id.clone())
        .collect();
    assert_eq!(video_ids.len(), 3, "three video devices advertised");
    for id in &video_ids {
        assert!(
            accepted.contains(id),
            "list-devices id {id} is not an accepted switch-input target"
        );
    }
    assert!(video_ids.contains(&"/dev/video0".to_string()));
    assert!(video_ids.contains(&"/dev/video4".to_string()));
}

/// A UVC H.264 camera carrying a USB vendor:product — the DJI Osmo Pocket 3
/// shape. Its caps advertise BOTH compressed codecs so the codec-matched picker
/// can be steered to either `InputKind` from one fixture.
fn uvc_camera(path: &str, vid: &str, pid: &str) -> DiscoveredDevice {
    video(
        "DJIPocket3: OsmoPocket3",
        path,
        &["video/x-h264", "video/x-h265"],
    )
    .with_hints(PlatformHints {
        driver: Some("uvcvideo".into()),
        bus: Some("usb-fc880000.usb-1".into()),
        vendor_id: Some(vid.into()),
        product_id: Some(pid.into()),
        ..Default::default()
    })
}

fn uvc_index_of(kind: &InputKind) -> Option<String> {
    match kind {
        InputKind::UvcH264 { index, .. } | InputKind::UvcH265 { index, .. } => index.clone(),
        other => panic!("expected a UVC input kind, got {other:?}"),
    }
}

/// `libuvch264src` opens a USB device through libuvc, NOT a `/dev/videoN` node,
/// so the operator's selection only reaches it through the `index` selector. Left
/// unset the element takes its `"0"` default and opens whichever UVC device
/// libuvc enumerates first — on a two-camera board that is a different camera
/// than the one the operator picked.
#[test]
fn uvc_input_kinds_carry_the_selected_device_selector() {
    let device = uvc_camera("/dev/video3", "2ca3", "0023");

    for (intent, video, expected_tag) in [
        (CaptureIntent::Auto, VideoCodec::H264, "uvc_h264"),
        (CaptureIntent::Auto, VideoCodec::H265, "uvc_h265"),
        (
            CaptureIntent::Explicit(SourceKind::LibuvcH264),
            VideoCodec::H264,
            "uvc_h264",
        ),
        (
            CaptureIntent::Explicit(SourceKind::UvcH265),
            VideoCodec::H265,
            "uvc_h265",
        ),
    ] {
        let kind = resolve_input_kind(intent, &device, &Overrides::default(), video)
            .expect("uvc kind resolves");
        assert_eq!(kind.tag(), expected_tag);
        assert_eq!(
            uvc_index_of(&kind).as_deref(),
            Some("2ca3:0023"),
            "{expected_tag}: the selected device must reach libuvch264src"
        );
    }
}

/// The selector has to survive into the realized element, not just the kind —
/// `SourceSpec::build` is the one seam that turns it into the `index` property.
#[test]
fn uvc_source_spec_sets_the_libuvch264src_index_property() {
    let device = uvc_camera("/dev/video3", "2ca3", "0023");
    let kind = resolve_input_kind(
        CaptureIntent::Auto,
        &device,
        &Overrides::default(),
        VideoCodec::H264,
    )
    .expect("uvc kind resolves");

    let spec = SourceSpec::build(kind);
    let src = spec
        .elements
        .iter()
        .find(|e| e.factory == "libuvch264src")
        .expect("the uvc source element");
    let index = src
        .props
        .iter()
        .find(|(k, _)| k == "index")
        .map(|(_, v)| v.as_str());
    assert_eq!(index, Some("2ca3:0023"));
}

/// A device with no vendor:product yields no selector, so the element keeps its
/// own default rather than being handed a string that matches nothing.
#[test]
fn uvc_input_kind_omits_the_selector_when_the_device_has_no_vendor_product() {
    let device = video("Nameless UVC", "/dev/video9", &["video/x-h264"]);
    let kind = resolve_input_kind(
        CaptureIntent::Auto,
        &device,
        &Overrides::default(),
        VideoCodec::H264,
    )
    .expect("uvc kind resolves");
    assert_eq!(uvc_index_of(&kind), None);

    let spec = SourceSpec::build(kind);
    let src = spec
        .elements
        .iter()
        .find(|e| e.factory == "libuvch264src")
        .expect("the uvc source element");
    assert!(
        !src.props.iter().any(|(k, _)| k == "index"),
        "no selector ⇒ no index property at all"
    );
}

/// The 4K59.94 defect this locks: an RK3588 HDMI leg used to normalize through a
/// software `videoconvert` to I420, so every frame was colour-converted on the
/// CPU and then converted AGAIN inside `mpph26xenc` to its native NV12. Measured
/// on a Rock 5B+ against a 59.9 fps capture ceiling that shape delivered under
/// 8 fps; RGA on dmabuf straight to NV12 delivered 51.3.
///
/// Asserting the built leg, not the resolved `InputKind`: a correct `InputKind`
/// coexisted with the wrong graph for a whole prior fix attempt on this repo.
#[test]
fn an_rk3588_capture_leg_converts_in_hardware_straight_to_the_encoder_format() {
    let out = leg_output_caps(&Overrides::default(), HardwareKind::Rk3588);
    assert!(
        out.contains("format=NV12"),
        "RK3588 legs must present the `mpp*` encoders' native format: {out}"
    );

    let probe = [graph::ProbedConverter {
        factory: "v4l2video1convert".to_string(),
        node: "/dev/video1".to_string(),
        driver: "rockchip-rga".to_string(),
        card: "rga2".to_string(),
        advertises_nv16m: false,
    }];
    let leg = crate::engine::capture::build_capture_leg_spec_with_converter_probe(
        &InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        },
        &out,
        HardwareKind::Rk3588,
        &probe,
    )
    .expect("rk3588 hdmi leg builds");
    let factories: Vec<&str> = leg.elements.iter().map(|e| e.factory.as_str()).collect();
    assert!(
        !factories.contains(&"videoconvert"),
        "a software converter cannot keep up with 4K59.94: {factories:?}"
    );
    let converter = leg
        .elements
        .iter()
        .find(|e| e.factory == "v4l2video1convert")
        .expect("hardware converter");
    assert_eq!(
        converter.prop_value("output-io-mode"),
        Some("dmabuf-import")
    );
    assert_eq!(converter.prop_value("capture-io-mode"), Some("dmabuf"));
    let source = leg
        .elements
        .iter()
        .find(|e| e.factory == "v4l2src")
        .expect("v4l2 source");
    assert_eq!(source.prop_value("io-mode"), Some("dmabuf"));
}

#[test]
fn an_rk3588_capture_leg_targets_the_rga2_backed_converter_factory() {
    // Given RGA3 owns the generic factory and RGA2 has a node-derived factory,
    let probe = [
        graph::ProbedConverter {
            factory: "v4l2convert".to_string(),
            node: "/dev/video0".to_string(),
            driver: "rockchip-rga".to_string(),
            card: "rga3-core0".to_string(),
            advertises_nv16m: true,
        },
        graph::ProbedConverter {
            factory: "v4l2video1convert".to_string(),
            node: "/dev/video1".to_string(),
            driver: "rockchip-rga".to_string(),
            card: "rga2".to_string(),
            advertises_nv16m: false,
        },
    ];
    let out = leg_output_caps(&Overrides::default(), HardwareKind::Rk3588);

    // When the production RK3588 normalization is built from that probe,
    let leg = crate::engine::capture::build_capture_leg_spec_with_converter_probe(
        &InputKind::HdmiV4l2 {
            device: "/dev/video2".to_string(),
        },
        &out,
        HardwareKind::Rk3588,
        &probe,
    )
    .expect("rk3588 hdmi leg builds");

    // Then the converter element is RGA2's factory, never the ambiguous generic.
    assert!(leg
        .elements
        .iter()
        .any(|element| element.factory == "v4l2video1convert"));
    assert!(!leg
        .elements
        .iter()
        .any(|element| element.factory == "v4l2convert"));
}

/// The negative control: a software platform keeps the historical leg shape
/// byte-for-byte, so this fix cannot regress generic/jetson/n100 boards.
#[test]
fn a_software_platform_keeps_the_historical_leg_shape() {
    let out = leg_output_caps(&Overrides::default(), HardwareKind::Generic);
    assert_eq!(
        out,
        "video/x-raw,format=I420,width=640,height=480,framerate=30/1"
    );
    let leg = crate::engine::capture::build_capture_leg_spec(
        &InputKind::HdmiV4l2 {
            device: "/dev/video0".to_string(),
        },
        &out,
        HardwareKind::Generic,
    )
    .expect("generic hdmi leg builds");
    let factories: Vec<&str> = leg.elements.iter().map(|e| e.factory.as_str()).collect();
    assert!(factories.contains(&"videoconvert"), "{factories:?}");
    assert!(!factories.contains(&"v4l2convert"), "{factories:?}");
    let source = leg
        .elements
        .iter()
        .find(|e| e.factory == "v4l2src")
        .expect("v4l2 source");
    assert_eq!(source.prop_value("io-mode"), None);
}

#[test]
fn uvc_h264_capture_leg_plus_encode_tail_is_source_decode_ladder_encode() {
    let out = leg_output_caps(&Overrides::default(), HardwareKind::Generic);
    let leg = graph::build_capture_leg(
        &SourceSpec::build(InputKind::UvcH264 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: None,
            profile_high: false,
        }),
        Some("mppvideodec"),
        &LegNormalization::software(&out),
    );
    let lf: Vec<&str> = leg.elements.iter().map(|e| e.factory.as_str()).collect();
    let src = lf
        .iter()
        .position(|&e| e == "libuvch264src")
        .expect("source");
    let dec = lf
        .iter()
        .position(|&e| e == "mppvideodec")
        .expect("ladder decoder");
    assert!(src < dec, "source precedes the ladder decoder: {lf:?}");

    let base = graph::build(
        PlatformProfile::Rk3588,
        SourceKind::TestPattern,
        EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
        &Overrides::default(),
    )
    .expect("rk3588 encode base builds");
    let tail = build_encode_tail_spec(&base, VideoCodec::H265).expect("encode tail");
    let enc = tail
        .role_index(Role::Encoder)
        .expect("tail carries the encoder");
    assert_eq!(
        tail.elements[enc].factory, "mpph265enc",
        "the leg feeds the shared hardware H.265 encoder through the switch"
    );
}

#[test]
fn raw_family_leg_carries_no_decoder() {
    let leg = graph::build_capture_leg(
        &SourceSpec::build(InputKind::Camlink { device: None }),
        None,
        &LegNormalization::software("video/x-raw,format=I420,width=640,height=480,framerate=30/1"),
    );
    let lf: Vec<&str> = leg.elements.iter().map(|e| e.factory.as_str()).collect();
    assert_eq!(lf.first(), Some(&"v4l2src"), "{lf:?}");
    assert!(
        !lf.iter().any(|&e| e.ends_with("dec")),
        "no decode stage: {lf:?}"
    );
}

#[test]
fn network_leg_maps_only_rtmp_and_srt_intents() {
    assert_eq!(
        network_leg(CaptureIntent::Explicit(SourceKind::RtmpLocalhost)),
        Some((SourceKind::RtmpLocalhost, InputKind::RtmpLocalhost))
    );
    assert_eq!(
        network_leg(CaptureIntent::Explicit(SourceKind::SrtPort4000)),
        Some((
            SourceKind::SrtPort4000,
            InputKind::SrtIngest {
                port: SRT_INGEST_DEFAULT_PORT
            }
        ))
    );
    assert_eq!(network_leg(CaptureIntent::Explicit(SourceKind::Hdmi)), None);
    assert_eq!(network_leg(CaptureIntent::TestPattern), None);
    assert_eq!(network_leg(CaptureIntent::Auto), None);
}

#[test]
fn embedded_audio_gates_on_network_kind_and_absent_device() {
    let rtmp = InputKind::RtmpLocalhost;
    let srt = InputKind::SrtIngest {
        port: SRT_INGEST_DEFAULT_PORT,
    };
    let hdmi = InputKind::HdmiV4l2 {
        device: "/dev/hdmirx".into(),
    };

    assert!(network_embedded_audio_enabled(&rtmp, None));
    assert!(network_embedded_audio_enabled(&srt, None));
    assert!(network_embedded_audio_enabled(
        &rtmp,
        Some(&AudioConfig::default())
    ));
    // A blank/whitespace device is not a real ALSA selection — still embedded.
    assert!(network_embedded_audio_enabled(
        &rtmp,
        Some(&AudioConfig {
            device: Some("  ".into()),
            ..Default::default()
        })
    ));

    assert!(!network_embedded_audio_enabled(
        &rtmp,
        Some(&AudioConfig {
            device: Some("hw:1".into()),
            ..Default::default()
        })
    ));
    assert!(!network_embedded_audio_enabled(&hdmi, None));
}

#[test]
fn network_audio_branch_resolves_encoder_and_parser_by_codec() {
    let default = resolve_network_audio_branch(None);
    assert_eq!(default.encoder, "voaacenc");
    assert_eq!(default.parser, "aacparse");

    let opus = resolve_network_audio_branch(Some(&AudioConfig {
        codec: Some("opus".into()),
        ..Default::default()
    }));
    assert_eq!(opus.encoder, "opusenc");
    assert_eq!(opus.parser, "opusparse");

    let aac = resolve_network_audio_branch(Some(&AudioConfig {
        codec: Some("aac".into()),
        ..Default::default()
    }));
    assert_eq!(aac.encoder, "voaacenc");
    assert_eq!(aac.parser, "aacparse");
}

#[test]
fn network_source_elements_builds_srtsrc_caller_for_srt_ingest() {
    use gstreamer::prelude::*;

    if gstreamer::init().is_err() {
        eprintln!("SKIP network_source_elements_builds_srtsrc_caller: gstreamer init failed");
        return;
    }
    for f in ["srtsrc", "decodebin"] {
        if gstreamer::ElementFactory::find(f).is_none() {
            eprintln!("SKIP network_source_elements_builds_srtsrc_caller: '{f}' unavailable");
            return;
        }
    }

    let (source, demux) = network_source_elements(&InputKind::SrtIngest {
        port: SRT_INGEST_DEFAULT_PORT,
    })
    .expect("srt ingest source elements");

    assert_eq!(source.factory().expect("factory").name(), "srtsrc");
    assert_eq!(demux.factory().expect("factory").name(), "decodebin");
    assert_eq!(
        source.property::<String>("uri"),
        "srt://127.0.0.1:4001?streamid=read:publish/live"
    );
    assert!(
        !source.property::<bool>("wait-for-connection"),
        "wait-for-connection must be off so a down publisher never blocks PLAYING"
    );
}

// --- ADR-0008 §10: the exact-capability contract ----------------------------

/// A device whose two media types offer HONESTLY DIFFERENT ladders — the shape
/// that produced frontend #244. H.264 tops out at 1080p30; MJPEG offers 720p60
/// and nothing at 1080p at all.
fn asymmetric_ladders() -> DiscoveredDevice {
    DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1").with_caps_entries(vec![
        CapsEntry::new("video/x-h264")
            .dims(1920, 1080)
            .framerate("30/1"),
        CapsEntry::new("image/jpeg")
            .dims(1280, 720)
            .framerate("60/1"),
    ])
}

fn cap(width: u32, height: u32, framerate: &str, media_type: &str) -> CaptureCap {
    CaptureCap {
        width: Some(width),
        height: Some(height),
        framerate: Some(framerate.to_string()),
        media_type: Some(media_type.to_string()),
    }
}

#[test]
fn the_engine_reports_each_media_types_mode_ladder_verbatim() {
    let wire = map_devices_with(
        &[asymmetric_ladders()],
        |_| DvProbe::Unsupported,
        no_deliverable_verdict,
    );
    let caps = wire[0].caps.as_ref().expect("the device reported caps");

    // Every mode carries its own media_type, in the order the device advertised
    // them: no widening, no re-ordering, no ladder merged into another.
    assert_eq!(
        caps,
        &vec![
            cap(1920, 1080, "30/1", "video/x-h264"),
            cap(1280, 720, "60/1", "image/jpeg"),
        ]
    );
}

#[test]
fn no_mode_is_synthesized_for_a_media_type_the_device_never_advertised() {
    let wire = map_devices_with(
        &[asymmetric_ladders()],
        |_| DvProbe::Unsupported,
        no_deliverable_verdict,
    );
    let caps = wire[0].caps.as_ref().expect("the device reported caps");

    // A media type the device never advertised gets no entry at all — not even a
    // "reasonable default".
    assert!(caps
        .iter()
        .all(|c| c.media_type.as_deref() != Some("video/x-h265")));
    // And neither ladder inherits the other's modes. Unioning them is what
    // produced a 1080p60 the device could not deliver (`not-negotiated`).
    assert!(!caps.contains(&cap(1920, 1080, "60/1", "image/jpeg")));
    assert!(!caps.contains(&cap(1280, 720, "60/1", "video/x-h264")));
    assert!(!caps.contains(&cap(1920, 1080, "60/1", "video/x-h264")));
}

// --- Todo 18: mode-aware start ----------------------------------------------

/// The DJI Osmo Pocket 3 as the board actually reports it: BOTH codecs on ONE
/// node, plus the 4K60 rung only H.264 offers (descriptor-verified 2026-07-31).
fn dual_format_osmo() -> DiscoveredDevice {
    DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1").with_caps_entries(vec![
        CapsEntry::new("video/x-h264")
            .dims(3840, 2160)
            .framerate("60/1"),
        CapsEntry::new("video/x-h264")
            .dims(1920, 1080)
            .framerate("30/1"),
        CapsEntry::new("image/jpeg")
            .dims(1920, 1080)
            .framerate("30/1"),
    ])
}

/// Without a mode the precedence rule stands — this is the pre-0.11.0 behaviour
/// every existing caller gets, and the reason MJPEG was unreachable.
#[test]
fn a_dual_format_camera_still_defaults_to_the_precedence_family() {
    let device = dual_format_osmo();
    let ovr = Overrides::default();

    let kind = resolve_input_kind(CaptureIntent::Auto, &device, &ovr, VideoCodec::H264)
        .expect("auto resolves");
    assert!(
        matches!(kind, InputKind::UvcH264 { .. }),
        "unchanged default: {kind:?}"
    );
}

/// The contract's whole purpose: naming the MJPEG mode reaches the v4l2 leg of a
/// camera precedence would otherwise pin to H.264 forever.
#[test]
fn naming_the_mjpeg_mode_selects_the_v4l2_leg_on_a_dual_format_camera() {
    let device = dual_format_osmo();
    let ovr = Overrides::default();

    let kind = resolve_input_kind_in_mode(
        CaptureIntent::Auto,
        &device,
        &ovr,
        VideoCodec::H264,
        Some(CaptureFamily::Mjpeg),
    )
    .expect("the device offers image/jpeg");

    match kind {
        InputKind::Mjpeg { device: path, .. } => {
            assert_eq!(
                path.as_deref(),
                Some("/dev/video1"),
                "the MJPEG leg opens the device's v4l2 node"
            );
        }
        other => panic!("mjpeg mode must resolve to the v4l2 MJPEG leg, got {other:?}"),
    }
}

/// The reverse selection is equally explicit, and still routes through libuvc —
/// the board proved H.264 is NOT reachable via `v4l2src` on this camera.
#[test]
fn naming_the_h264_mode_selects_the_libuvc_leg() {
    let device = dual_format_osmo();
    let ovr = Overrides::default();

    let kind = resolve_input_kind_in_mode(
        CaptureIntent::Auto,
        &device,
        &ovr,
        VideoCodec::H264,
        Some(CaptureFamily::UvcH264),
    )
    .expect("the device offers video/x-h264");
    assert!(matches!(kind, InputKind::UvcH264 { .. }), "{kind:?}");
}

/// Fail closed. An operator who asked for a mode the camera does not have must be
/// told so — silently starting the default family would stream a mode they did
/// not choose, with nothing on the wire to reveal it.
#[test]
fn a_mode_the_device_does_not_offer_is_a_typed_reject_not_a_fallback() {
    let h264_only = video("Mono-format cam", "/dev/video1", &["video/x-h264"]);
    let ovr = Overrides::default();

    let err = resolve_input_kind_in_mode(
        CaptureIntent::Auto,
        &h264_only,
        &ovr,
        VideoCodec::H264,
        Some(CaptureFamily::Mjpeg),
    )
    .expect_err("a device without image/jpeg cannot serve the mjpeg mode");

    assert!(
        matches!(err, EngineError::ParamsInvalid(ref m) if m.contains("image/jpeg")),
        "the reject must name the mode that could not be served: {err:?}"
    );
}

/// `hdmi`/`camlink`/`audio`/`test`/`network` classify a DEVICE; they are not
/// capture modes. Accepting them would let a caller believe a selection happened.
#[test]
fn a_wire_kind_that_names_no_capture_mode_is_rejected() {
    for kind in [
        CaptureDeviceKind::Hdmi,
        CaptureDeviceKind::Camlink,
        CaptureDeviceKind::Audio,
        CaptureDeviceKind::Test,
        CaptureDeviceKind::Network,
    ] {
        assert!(
            requested_capture_mode(Some(kind)).is_err(),
            "'{}' is a device classification, not a selectable mode",
            kind.as_str()
        );
    }

    for (kind, family) in [
        (CaptureDeviceKind::UvcH264, CaptureFamily::UvcH264),
        (CaptureDeviceKind::UvcH265, CaptureFamily::UvcH265),
        (CaptureDeviceKind::Mjpeg, CaptureFamily::Mjpeg),
    ] {
        assert_eq!(requested_capture_mode(Some(kind)).unwrap(), Some(family));
    }

    assert_eq!(
        requested_capture_mode(None).unwrap(),
        None,
        "absent stays absent — precedence resolution, unchanged"
    );
}

/// A mode names a format of ONE camera. Forcing it onto every other discovered
/// device would reject unrelated legs whose hardware simply does not offer it,
/// and a single MJPEG pick would fail the whole multi-camera start.
#[test]
fn a_mode_applies_only_to_the_selected_device() {
    let selected = "/dev/video1";
    let overrides = Overrides::default();
    let out_caps = leg_output_caps(&overrides, HardwareKind::Generic);
    let build = CaptureLegBuild {
        out_caps: &out_caps,
        intent: CaptureIntent::Auto,
        selected: Some(selected),
        overrides: &overrides,
        platform: HardwareKind::Generic,
        video: VideoCodec::H264,
        input_mode: Some(CaptureFamily::Mjpeg),
    };

    let osmo = dual_format_osmo();
    let other = video("HDMI-RX", "/dev/video0", &["video/x-raw"]);

    assert_eq!(build.mode_for(&osmo), Some(CaptureFamily::Mjpeg));
    assert_eq!(
        build.mode_for(&other),
        None,
        "an unrelated raw device must not be forced into the MJPEG mode"
    );
}
