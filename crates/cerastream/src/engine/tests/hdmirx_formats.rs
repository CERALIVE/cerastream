use super::capture::hdmirx::{build, Colorimetry, CurrentFormat};
use cerastream_core::graph::GraphSpec;
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::CaptureCause;

const TARGET: &str = "video/x-raw,format=NV12,width=1920,height=1080,framerate=60/1";

#[test]
fn auto_and_explicit_raw_modes_keep_the_physical_hdmi_receiver_identity() {
    use super::capture::{resolve_input_kind_in_mode, CaptureIntent};
    use cerastream_core::{
        graph::{Overrides, SourceKind, VideoCodec},
        sources::{CapsEntry, DiscoveredDevice, InputKind, PlatformHints},
    };
    let device = DiscoveredDevice::video("HDMI", "/dev/video7")
        .with_hints(PlatformHints {
            driver: Some("rk_hdmirx".into()),
            ..Default::default()
        })
        .with_caps_entries(vec![CapsEntry::new("video/x-raw")]);
    for (intent, mode) in [
        (CaptureIntent::Auto, None),
        (CaptureIntent::Explicit(SourceKind::Camlink), None),
        (
            CaptureIntent::Auto,
            Some(super::devices::CaptureFamily::Raw),
        ),
    ] {
        let kind = resolve_input_kind_in_mode(
            intent,
            &device,
            &Overrides::default(),
            VideoCodec::H264,
            mode,
        )
        .unwrap();
        assert_eq!(
            kind,
            InputKind::HdmiV4l2 {
                device: "/dev/video7".into()
            }
        );
    }
}

fn node(fourcc: &[u8; 4]) -> CurrentFormat {
    let mut bytes = [0; 200];
    for (offset, word) in [
        (0, 1920u32),
        (4, 1080),
        (8, u32::from_le_bytes(*fourcc)),
        (12, 1),
        (16, 3),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    bytes[182] = 2;
    bytes[183] = 2;
    bytes[184] = 1;
    super::capture::hdmirx::node::decode_format(9, &bytes, "60/1".into()).expect("mock G_FMT")
}

fn graph(current: &CurrentFormat, target: &str) -> Result<GraphSpec, CaptureCause> {
    build("/dev/mock-hdmirx", target, current, || {
        let profile = cerastream_hal::profile(HardwareKind::Rk3588);
        super::converter_preflight::resolve_from_probe(profile.capture_normalization(), true)
    })
}

#[test]
fn nv12_native_direct_import_has_no_converter() {
    // Given a current progressive NV12 node exactly matching the encoder target.
    let current = node(b"NV12");
    // When the graph is built, even an absent converter must not prevent import.
    let result = build("/dev/mock-hdmirx", TARGET, &current, || {
        Err(CaptureCause::NoSiliconConverter)
    })
    .expect("native import");
    // Then the graph contains only the source, caps and queue, with DMA-BUF export.
    assert_eq!(
        result
            .elements
            .iter()
            .map(|e| e.factory.as_str())
            .collect::<Vec<_>>(),
        ["v4l2src", "capsfilter", "capsfilter", "queue"]
    );
    assert_eq!(result.elements[0].prop_value("io-mode"), Some("dmabuf"));
}

#[test]
fn nv12_scaled_keeps_the_silicon_converter() {
    // Given a source larger than the requested output.
    let current = CurrentFormat {
        width: 3840,
        height: 2160,
        ..node(b"NV12")
    };
    // When normalized to 1080p.
    let result = graph(&current, TARGET).expect("scaled graph");
    // Then scaling is RGA-only.
    assert!(result.factories().contains_key("rgaconvert"));
    cerastream_core::graph::audit_rk3588_graph(&result).expect("silicon policy");
}

fn colors(graph: &GraphSpec) -> Vec<gstreamer_video::VideoColorimetry> {
    use std::str::FromStr;
    graph
        .elements
        .iter()
        .filter_map(|element| element.prop_value("caps"))
        .map(|value| {
            let spec = cerastream_core::graph::ElementSpec::caps(value);
            let filter = gstreamer::ElementFactory::make("capsfilter")
                .build()
                .expect("capsfilter");
            cerastream_core::graph::properties::apply_properties(&filter, &spec)
                .expect("real property call");
            use gstreamer::prelude::*;
            let caps = filter.property::<gstreamer::Caps>("caps");
            let value = caps
                .structure(0)
                .expect("raw structure")
                .get::<String>("colorimetry")
                .expect("explicit colorimetry");
            gstreamer_video::VideoColorimetry::from_str(&value).expect("GStreamer colorimetry")
        })
        .collect()
}

#[test]
fn nv16_passes_reported_colorimetry_to_rga_and_vui_caps() {
    // Given a BT.709 limited-range NV16 node.
    let current = node(b"NV16");
    // When its current format is normalized.
    let result = graph(&current, TARGET).expect("NV16 graph");
    // Then the converter is bracketed by explicit BT.709 input/output caps.
    assert_eq!(result.elements[2].factory, "rgaconvert");
    let values = colors(&result);
    for value in values {
        assert_eq!(value.matrix(), gstreamer_video::VideoColorMatrix::Bt709);
        assert_eq!(
            value.primaries(),
            gstreamer_video::VideoColorPrimaries::Bt709
        );
        assert_eq!(
            value.transfer(),
            gstreamer_video::VideoTransferFunction::Bt709
        );
        assert_eq!(value.range(), gstreamer_video::VideoColorRange::Range16_235);
    }
}

#[test]
fn the_composition_secondary_bgra_target_is_full_range_rgb() {
    use cerastream_core::graph::{Framerate, Overrides, Resolution};
    // Given the BT.709 LIMITED-range NV16 mode both RK3588 HDMI receivers report,
    let current = CurrentFormat {
        width: 3840,
        height: 2160,
        ..node(b"NV16")
    };
    let overrides = Overrides {
        resolution: Some(Resolution::P1080),
        framerate: Some(Framerate::F30),
        ..Overrides::default()
    };
    // When the leg is built for the composition SECONDARY's own BGRA target,
    let secondary = super::composition::composition_caps(&overrides, "BGRA");
    let values = colors(&graph(&current, &secondary).expect("BGRA secondary graph"));
    // Then the source side still describes the limited-range BT.709 it really is,
    assert_eq!(values[0].matrix(), gstreamer_video::VideoColorMatrix::Bt709);
    assert_eq!(
        values[0].range(),
        gstreamer_video::VideoColorRange::Range16_235
    );
    // and the RGB side claims FULL range — the only RGB librga's CSC can write.
    // Reusing the source range there emitted `2:1:5:1`, which `rgaconvert` refuses
    // with "negotiated matrix or range is unsupported by librga CSC" (F2).
    assert_eq!(values[1].matrix(), gstreamer_video::VideoColorMatrix::Rgb);
    assert_eq!(
        values[1].range(),
        gstreamer_video::VideoColorRange::Range0_255
    );
    // And the PRIMARY's YUV target is untouched: it still carries the source range.
    let primary = super::composition::composition_caps(&overrides, "NV12");
    let primary_values = colors(&graph(&current, &primary).expect("NV12 primary graph"));
    assert_eq!(
        primary_values[1].matrix(),
        gstreamer_video::VideoColorMatrix::Bt709
    );
    assert_eq!(
        primary_values[1].range(),
        gstreamer_video::VideoColorRange::Range16_235
    );
}

#[test]
fn bgr24_passes_rgb_input_and_yuv_output_colorimetry() {
    // Given explicit full-range sRGB BGR24, distinct from the NV16 defaults.
    let current = CurrentFormat {
        colorimetry: Colorimetry {
            colorspace: 8,
            ycbcr_enc: 2,
            xfer_func: 2,
            quantization: 1,
        },
        ..node(b"BGR3")
    };
    // When converted for the encoder.
    let result = graph(&current, TARGET).expect("BGR graph");
    // Then RGB is not incorrectly tagged as a YUV input matrix.
    assert_eq!(result.elements[2].factory, "rgaconvert");
    let values = colors(&result);
    assert_eq!(values.len(), 2);
    assert_eq!(values[0].matrix(), gstreamer_video::VideoColorMatrix::Rgb);
    assert_eq!(values[1].matrix(), gstreamer_video::VideoColorMatrix::Bt709);
    for value in values {
        assert_eq!(value.range(), gstreamer_video::VideoColorRange::Range0_255);
        assert_eq!(
            value.transfer(),
            gstreamer_video::VideoTransferFunction::Srgb
        );
    }
}

#[test]
fn nv24_is_a_typed_unsupported_format_degraded_posture() {
    // Given defensive 4:4:4 input unsupported by the current RGA contract.
    let current = node(b"NV24");
    // When start readiness is planned alongside a working input.
    let cause = graph(&current, TARGET).expect_err("NV24 refusal");
    let plan = super::capture_resilience::plan_capture_start(&[
        super::capture_resilience::CaptureLegOutcome::unavailable("hdmi", cause),
        super::capture_resilience::CaptureLegOutcome::playable("usb"),
    ]);
    // Then the engine stays in degraded posture with a machine-readable cause.
    assert_eq!(cause, CaptureCause::UnsupportedFormat);
    assert_eq!(serde_json::to_value(cause).unwrap(), "unsupported-format");
    assert!(matches!(
        plan,
        super::capture_resilience::CaptureStartPlan::Degraded { .. }
    ));
}

#[test]
fn interlaced_is_refused_without_constructing_a_deinterlacer() {
    // Given every V4L2 field-bearing mode, including separate and alternate fields.
    for field in 2..=9 {
        let current = CurrentFormat {
            field,
            ..node(b"NV12")
        };
        // When building, refusal must precede any converter activation.
        let result = build("/dev/mock-hdmirx", TARGET, &current, || {
            panic!("refused before activation")
        });
        // Then no graph exists and the silicon allow-list rejects software deinterlace.
        assert_eq!(result, Err(CaptureCause::InterlacedUnsupported));
    }
    assert!(cerastream_core::graph::audit_rk3588_factory("deinterlace").is_err());
    assert_eq!(
        serde_json::to_value(CaptureCause::InterlacedUnsupported).unwrap(),
        "interlaced-unsupported"
    );
}

#[test]
fn dvi_without_infoframe_defaults_to_rgb_full_range() {
    // Given BGR24 without any InfoFrame color values.
    let current = CurrentFormat {
        colorimetry: Colorimetry::default(),
        ..node(b"BGR3")
    };
    // When normalizing the DVI source.
    let result = graph(&current, TARGET).expect("DVI graph");
    // Then both ranges are full and the converter input is RGB.
    let values = colors(&result);
    assert_eq!(values[0].matrix(), gstreamer_video::VideoColorMatrix::Rgb);
    for value in values {
        assert_eq!(value.range(), gstreamer_video::VideoColorRange::Range0_255);
    }
}

#[test]
fn nv12_framerate_change_keeps_rga_and_rate_adaptation() {
    let current = CurrentFormat {
        framerate: "60000/1001".into(),
        ..node(b"NV12")
    };
    let result = graph(&current, TARGET).expect("rate conversion");
    assert!(result.factories().contains_key("rgaconvert"));
    assert!(result.factories().contains_key("videorate"));
}

#[test]
fn nv12_requested_crop_or_rotation_never_bypasses_rga() {
    for properties in [&[("rotation", "180")][..], &[("crop-x", "16")][..]] {
        let current = node(b"NV12");
        let target = super::capture::hdmirx::Target {
            out_caps: TARGET,
            transform_properties: properties,
        };
        let result = build("/dev/mock-hdmirx", target, &current, || {
            let profile = cerastream_hal::profile(HardwareKind::Rk3588);
            super::converter_preflight::resolve_from_probe(profile.capture_normalization(), true)
        })
        .expect("transformed native input");
        let converter = result
            .elements
            .iter()
            .find(|e| e.factory == "rgaconvert")
            .expect("RGA required");
        for (key, value) in properties {
            assert_eq!(converter.prop_value(key), Some(*value));
        }
    }
}

#[test]
fn unknown_field_and_hdr_are_refused_instead_of_assumed_progressive_sdr() {
    assert_eq!(
        graph(
            &CurrentFormat {
                field: 0,
                ..node(b"NV12")
            },
            TARGET
        ),
        Err(CaptureCause::NegotiationFailed)
    );
    let mut hdr = node(b"NV12");
    hdr.colorimetry.xfer_func = 7;
    assert_eq!(graph(&hdr, TARGET), Err(CaptureCause::UnsupportedFormat));
}

#[test]
fn colorimetry_reaches_encoder_sink_through_real_switch_caps_events() {
    use gst::prelude::*;
    use gstreamer as gst;
    use std::str::FromStr;
    // Given the production output caps of a BT.601 limited HDMI source.
    let current = CurrentFormat {
        colorimetry: Colorimetry {
            colorspace: 1,
            ycbcr_enc: 1,
            xfer_func: 1,
            quantization: 2,
        },
        ..node(b"NV16")
    };
    let spec = graph(&current, TARGET).expect("capture spec");
    let output = &spec.elements[spec.elements.len() - 2];
    let pipeline = gst::Pipeline::new();
    let source = gstreamer_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .caps(&gst::Caps::from_str(TARGET).unwrap())
        .build();
    let filter = gst::ElementFactory::make("capsfilter").build().unwrap();
    cerastream_core::graph::properties::apply_properties(&filter, output).unwrap();
    let switch = gst::ElementFactory::make("fallbackswitch")
        .property("auto-switch", false)
        .build()
        .unwrap();
    let encoder = gst::ElementFactory::make("identity")
        .name("encoder-contract-sink")
        .build()
        .unwrap();
    let sink = gstreamer_app::AppSink::builder().sync(false).build();
    pipeline
        .add_many([
            source.upcast_ref(),
            &filter,
            &switch,
            &encoder,
            sink.upcast_ref(),
        ])
        .unwrap();
    source.link(&filter).unwrap();
    let switch_pad = switch.request_pad_simple("sink_%u").unwrap();
    filter.static_pad("src").unwrap().link(&switch_pad).unwrap();
    gst::Element::link_many([&switch, &encoder, sink.upcast_ref()]).unwrap();
    // When a frame crosses the real switch and encoder-input boundary.
    pipeline.set_state(gst::State::Playing).unwrap();
    let mut buffer = gst::Buffer::with_size(1920 * 1080 * 3 / 2).unwrap();
    buffer.make_mut().set_pts(gst::ClockTime::ZERO);
    source.push_buffer(buffer).unwrap();
    let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(2));
    let caps = encoder.static_pad("sink").unwrap().current_caps();
    pipeline.set_state(gst::State::Null).unwrap();
    // Then all four color fields reach the sink whose MPP implementation writes VUI.
    assert!(sample.is_some(), "a frame must actually flow");
    let info = gstreamer_video::VideoInfo::from_caps(&caps.expect("encoder caps")).unwrap();
    assert_eq!(
        info.colorimetry().matrix(),
        gstreamer_video::VideoColorMatrix::Bt601
    );
    assert_eq!(
        info.colorimetry().primaries(),
        gstreamer_video::VideoColorPrimaries::Smpte170m
    );
    assert_eq!(
        info.colorimetry().transfer(),
        gstreamer_video::VideoTransferFunction::Bt709
    );
    assert_eq!(
        info.colorimetry().range(),
        gstreamer_video::VideoColorRange::Range16_235
    );
}

#[test]
fn source_change_before_bus_error_does_not_surface_raw_only_source_failure() {
    use super::capture_resilience_tests::{streaming_engine, teardown_live_session};
    use cerastream_ipc::events::Event;
    use gstreamer::prelude::*;
    gstreamer::init().unwrap();
    let (engine, _) = streaming_engine(vec![cerastream_core::sources::DiscoveredDevice::video(
        "HDMI", "hdmi",
    )]);
    let source = {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.rebind.as_mut().unwrap().source_changes.insert(
            "hdmi".into(),
            super::capture::hdmirx::node::SourceChanges::Mock(std::sync::atomic::AtomicBool::new(
                true,
            ))
            .into(),
        );
        session
            .legs
            .iter()
            .find(|leg| leg.id == "hdmi")
            .unwrap()
            .elements[0]
            .clone()
    };
    let router = super::capture_rebind::bus_error::CaptureErrorRouter::live(engine.inner.clone());
    let event = router.route(Some(source.upcast_ref()), "raw driver error");
    assert!(matches!(
        event,
        Some(Event::Error {
            capture_cause: Some(CaptureCause::SourceChanged),
            ..
        })
    ));
    assert!(engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .degraded_inputs
        .contains(&"hdmi".into()));
    teardown_live_session(&engine);
}

#[test]
fn source_change_emits_typed_notice_and_rejoins_through_existing_tick() {
    use super::capture_resilience_tests::{streaming_engine, teardown_live_session};
    use cerastream_core::sources::DiscoveredDevice;
    use cerastream_ipc::events::Event;
    // Given an unchanged registry and a live HDMI capture leg.
    gstreamer::init().expect("GStreamer");
    let (engine, mut events) = streaming_engine(vec![DiscoveredDevice::video("HDMI", "hdmi")]);
    let session_id = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .session_id
        .clone();
    let updated = CurrentFormat {
        width: 3840,
        height: 2160,
        ..node(b"NV16")
    };
    let rebuilt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = rebuilt.clone();
    engine.set_test_leg_realizer(std::sync::Arc::new(move |pipeline, switch, id, index| {
        let spec = graph(&updated, TARGET).expect("fresh format negotiation");
        assert!(spec.factories().contains_key("rgaconvert"));
        assert!(spec.elements[1]
            .prop_value("caps")
            .unwrap()
            .contains("3840"));
        observed.store(true, std::sync::atomic::Ordering::SeqCst);
        super::capture_resilience_tests::realize_fake_playable(pipeline, switch, id, index)
            .map(Some)
    }));
    // When the event handler consumes SOURCE_CHANGE and the ordinary rebind tick runs.
    engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .rebind
        .as_mut()
        .unwrap()
        .source_changes
        .insert(
            "hdmi".into(),
            super::capture::hdmirx::node::SourceChanges::Mock(std::sync::atomic::AtomicBool::new(
                true,
            ))
            .into(),
        );
    engine.capture_rebind_tick();
    // Then it remains the same session, with the capture leg restored and a typed event.
    let mut changed = false;
    while let Ok(event) = events.try_recv() {
        changed |= matches!(
            event.params,
            Event::Error {
                capture_cause: Some(CaptureCause::SourceChanged),
                ..
            }
        );
    }
    assert!(changed);
    assert!(rebuilt.load(std::sync::atomic::Ordering::SeqCst));
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert_eq!(session.session_id, session_id);
        assert!(session
            .legs
            .iter()
            .any(|leg| leg.id == "hdmi" && leg.is_capture));
        assert!(session.degraded_inputs.is_empty());
    }
    teardown_live_session(&engine);
}
