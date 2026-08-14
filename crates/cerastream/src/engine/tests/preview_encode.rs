//! Todo 8 — the live preview branch's encoder selection.
//!
//! Every branch of the fallback taxonomy, the semantic `reload-config` round
//! trip, and the default-off guarantee. Nothing here needs a Rockchip board: the
//! taxonomy takes the platform's descriptor as a PARAMETER, so a synthetic
//! descriptor pointed at factories that really are (or really are not) installed
//! on the host exercises the same code the shipped board runs — including the
//! property preflight, which runs against the REAL GStreamer element class.

use cerastream_core::config::{Config, PreviewEncodeMode as ConfigPreviewEncodeMode};
use cerastream_core::preview::{PreviewEncode, PREVIEW_BITRATE_BPS};
use cerastream_hal::{
    BitrateUnit, Codec, HardwareKind, HeaderEmission, KeyframeIntervalUnit, PreviewBitrateProperty,
    PreviewCapsContract, PreviewDimensionSource, PreviewEncoderSpec, PreviewFramerateHandling,
    PreviewKeyframeContract,
};
use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::messages::{
    PreviewEncodeFallback, PreviewEncodeMode, ReloadConfigParams, ReloadConfigResult,
};

use super::preview_encode::{config_mode_from_wire, resolve_preview_encode};
use super::Engine;

const KEY_INT_MAX: u32 = 15;

fn init() {
    gstreamer::init().expect("gst init");
}

/// A descriptor shaped exactly like a shipped one, but pointed at whichever
/// element and properties a given test needs. `x264enc` stands in for "a factory
/// that is installed" — the preflight only cares whether the class takes the
/// properties, which is the real question on a real board too.
fn descriptor(
    element: &'static str,
    bitrate_property: &'static str,
    keyframe_property: &'static str,
    static_properties: &'static [(&'static str, &'static str)],
) -> PreviewEncoderSpec {
    PreviewEncoderSpec {
        element,
        codec: Codec::H264,
        bitrate: PreviewBitrateProperty {
            property: bitrate_property,
            unit: BitrateUnit::KilobitsPerSecond,
            scale_divisor: 1000,
        },
        keyframe: PreviewKeyframeContract {
            interval_property: keyframe_property,
            interval_unit: KeyframeIntervalUnit::Frames,
            headers: HeaderEmission::ParserRepeatsHeaders,
        },
        caps: PreviewCapsContract {
            input_format: "I420",
            dimensions: PreviewDimensionSource::SinkCaps,
            framerate: PreviewFramerateHandling::InheritUpstream,
            dimension_alignment: 2,
        },
        static_properties,
    }
}

/// A descriptor whose element really is installed and really does take every
/// property it declares.
fn satisfiable() -> PreviewEncoderSpec {
    descriptor(
        "x264enc",
        "bitrate",
        "key-int-max",
        &[("tune", "zerolatency"), ("speed-preset", "ultrafast")],
    )
}

// ---- (a) no capability: software, and NOT a fallback ----

/// A platform that publishes nothing never OFFERED hardware preview, so there is
/// nothing to have fallen back from. Reporting a fallback here would tell an
/// operator their board failed at something it never claimed.
#[test]
fn a_platform_without_the_capability_is_software_and_not_a_fallback() {
    init();
    for requested in [PreviewEncodeMode::Software, PreviewEncodeMode::Hardware] {
        let resolution = resolve_preview_encode(None, requested, KEY_INT_MAX);
        assert!(matches!(resolution.encode, PreviewEncode::X264 { .. }));
        assert_eq!(resolution.fallback, None);
        assert_eq!(
            resolution.selected, None,
            "a platform with no descriptor must not advertise the toggle"
        );
    }
}

/// Asking for software on a capable board is a CHOICE, not a fallback.
#[test]
fn choosing_software_on_a_capable_platform_is_not_a_fallback() {
    init();
    let resolution = resolve_preview_encode(
        Some(satisfiable()),
        PreviewEncodeMode::Software,
        KEY_INT_MAX,
    );
    assert!(matches!(resolution.encode, PreviewEncode::X264 { .. }));
    assert_eq!(resolution.fallback, None);
    assert_eq!(
        resolution.selected,
        Some(satisfiable().element),
        "a capable board still names the encoder it did not use"
    );
}

// ---- (b) factory absent at construction ----

#[test]
fn an_uninstalled_factory_falls_back_with_factory_missing() {
    init();
    let spec = descriptor("no-such-preview-encoder", "bitrate", "gop", &[]);
    let resolution = resolve_preview_encode(Some(spec), PreviewEncodeMode::Hardware, KEY_INT_MAX);
    assert!(matches!(resolution.encode, PreviewEncode::X264 { .. }));
    assert_eq!(
        resolution.fallback,
        Some(PreviewEncodeFallback::FactoryMissing)
    );
    assert_eq!(
        resolution.selected,
        Some("no-such-preview-encoder"),
        "the platform still declares the capability — only the image lacks the plugin"
    );
}

// ---- (c) factory present, property refused ----

/// The failure fixture drives the REAL preflight seam: `x264enc` is installed and
/// genuinely has no `rc-mode`, so this is the same code path a board with a
/// mismatched plugin package would take — not a mocked rejection.
#[test]
fn a_refused_property_falls_back_and_names_the_property() {
    init();
    let spec = descriptor(
        "x264enc",
        "bitrate",
        "key-int-max",
        &[("rc-mode", "cbr"), ("zero-copy-pkt", "0")],
    );
    let resolution = resolve_preview_encode(Some(spec), PreviewEncodeMode::Hardware, KEY_INT_MAX);
    assert!(matches!(resolution.encode, PreviewEncode::X264 { .. }));
    assert_eq!(
        resolution.fallback,
        Some(PreviewEncodeFallback::PropertyFailure {
            property: "rc-mode".to_string()
        })
    );
}

/// The other half of the same seam: a real property whose declared value does not
/// parse. `set_property_from_str` would have PANICKED here.
#[test]
fn an_unparseable_property_value_falls_back_and_names_the_property() {
    init();
    let spec = descriptor(
        "x264enc",
        "bitrate",
        "key-int-max",
        &[("speed-preset", "not-a-real-preset")],
    );
    let resolution = resolve_preview_encode(Some(spec), PreviewEncodeMode::Hardware, KEY_INT_MAX);
    assert_eq!(
        resolution.fallback,
        Some(PreviewEncodeFallback::PropertyFailure {
            property: "speed-preset".to_string()
        })
    );
}

/// Nothing half-built survives a (c) rejection: the software rebuild carries the
/// software element and NONE of the refused descriptor's properties.
#[test]
fn a_refused_descriptor_leaves_nothing_behind_for_the_rebuild() {
    init();
    let spec = descriptor("x264enc", "bitrate", "key-int-max", &[("rc-mode", "cbr")]);
    let resolution = resolve_preview_encode(Some(spec), PreviewEncodeMode::Hardware, KEY_INT_MAX);
    let encoder = resolution.leg_spec(HardwareKind::Generic).encode.clone();
    match encoder {
        PreviewEncode::X264 { speed_preset } => assert_eq!(speed_preset, "ultrafast"),
        other => panic!("the rebuild must be plain software, got {other:?}"),
    }
}

// ---- the honoured hardware path ----

/// A satisfiable descriptor reaches the graph CONFIGURED — static properties,
/// keyframe cadence, and a correctly-scaled bitrate. This is the assertion that
/// would have caught the bare-element bug.
#[test]
fn a_satisfiable_descriptor_is_honoured_with_every_declared_property() {
    init();
    let resolution = resolve_preview_encode(
        Some(satisfiable()),
        PreviewEncodeMode::Hardware,
        KEY_INT_MAX,
    );
    assert_eq!(resolution.fallback, None);
    assert!(resolution.is_hardware());
    let PreviewEncode::Hardware {
        factory,
        properties,
    } = resolution.encode
    else {
        panic!("a satisfiable descriptor must resolve to hardware");
    };
    assert_eq!(factory, "x264enc");
    let value = |name: &str| {
        properties
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(value("tune").as_deref(), Some("zerolatency"));
    assert_eq!(value("speed-preset").as_deref(), Some("ultrafast"));
    assert_eq!(value("key-int-max").as_deref(), Some("15"));
    assert_eq!(
        value("bitrate").as_deref(),
        Some((PREVIEW_BITRATE_BPS / 1000).to_string().as_str()),
        "the bitrate must be scaled by the descriptor's own divisor"
    );
}

/// A bits/second-scaled descriptor writes the raw bits/second value — the 1000x
/// error this scaling exists to prevent.
#[test]
fn the_bitrate_write_follows_the_descriptors_own_scale() {
    init();
    let mut spec = satisfiable();
    spec.bitrate = PreviewBitrateProperty {
        property: "bitrate",
        unit: BitrateUnit::BitsPerSecond,
        scale_divisor: 1,
    };
    let resolution = resolve_preview_encode(Some(spec), PreviewEncodeMode::Hardware, KEY_INT_MAX);
    let PreviewEncode::Hardware { properties, .. } = resolution.encode else {
        panic!("expected hardware");
    };
    assert!(properties
        .iter()
        .any(|(k, v)| k == "bitrate" && v == &PREVIEW_BITRATE_BPS.to_string()));
}

// ---- default-off ----

/// Shipped dark: a stock config resolves to software even on a platform that
/// publishes a capability.
#[test]
fn the_shipped_default_is_software_on_every_platform() {
    init();
    for platform in [
        HardwareKind::Generic,
        HardwareKind::Rk3588,
        HardwareKind::Jetson,
        HardwareKind::N100,
    ] {
        let engine = Engine::new(Config::default(), platform);
        let resolution = engine.preview_encode_resolution();
        assert!(
            matches!(resolution.encode, PreviewEncode::X264 { .. }),
            "{platform:?} must default to software preview"
        );
        assert_eq!(
            resolution.fallback, None,
            "{platform:?} reported a fallback"
        );
    }
}

// ---- the SEMANTIC reload-config round trip ----

fn reload(mode: PreviewEncodeMode) -> ReloadConfigParams {
    ReloadConfigParams {
        bitrate: None,
        srt: None,
        audio: None,
        preview_encode: Some(mode),
    }
}

/// The reload must WRITE the authoritative config, not echo the request back.
/// Asserting on `result.applied` alone would pass against a handler that does
/// nothing at all — which is exactly what this handler used to do.
#[tokio::test]
async fn reload_config_writes_the_authoritative_preview_encoder_for_the_next_session() {
    init();
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    assert_eq!(
        engine.preview_encode_resolution().requested,
        PreviewEncodeMode::Software,
        "the engine starts on the shipped default"
    );

    let result: ReloadConfigResult = engine
        .reload_config(reload(PreviewEncodeMode::Hardware))
        .await
        .expect("reload-config is idle-safe");
    assert_eq!(
        result.applied.preview_encode,
        Some(PreviewEncodeMode::Hardware)
    );

    // The fact landed in the config the NEXT session build reads …
    assert_eq!(
        engine.cfg.lock().preview.preview_encode,
        ConfigPreviewEncodeMode::Hardware
    );
    // … and that build resolves the REQUESTED encoder, honouring or falling back
    // according to what this host actually has installed.
    let resolution = engine.preview_encode_resolution();
    assert_eq!(resolution.requested, PreviewEncodeMode::Hardware);
    if resolution.is_hardware() {
        assert_eq!(resolution.fallback, None);
    } else {
        assert!(
            resolution.fallback.is_some(),
            "a hardware request that did not resolve to hardware MUST say why"
        );
    }

    // And it is reversible on the same idle-safe surface.
    engine
        .reload_config(reload(PreviewEncodeMode::Software))
        .await
        .expect("reload-config is idle-safe");
    assert_eq!(
        engine.cfg.lock().preview.preview_encode,
        ConfigPreviewEncodeMode::Software
    );
}

/// A reload that says nothing about the preview encoder must leave it alone —
/// every legacy caller sends exactly that.
#[tokio::test]
async fn a_reload_without_the_field_leaves_the_selection_untouched() {
    init();
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    engine
        .reload_config(reload(PreviewEncodeMode::Hardware))
        .await
        .expect("reload-config ok");
    engine
        .reload_config(ReloadConfigParams::default())
        .await
        .expect("legacy reload-config ok");
    assert_eq!(
        engine.cfg.lock().preview.preview_encode,
        ConfigPreviewEncodeMode::Hardware
    );
}

/// The wire enum and the config enum are separate types because `cerastream-ipc`
/// does not depend on `cerastream-core`. They must stay the same vocabulary.
#[test]
fn the_wire_and_config_vocabularies_stay_in_lockstep() {
    assert_eq!(
        config_mode_from_wire(PreviewEncodeMode::Software),
        ConfigPreviewEncodeMode::Software
    );
    assert_eq!(
        config_mode_from_wire(PreviewEncodeMode::Hardware),
        ConfigPreviewEncodeMode::Hardware
    );
    assert_eq!(
        ConfigPreviewEncodeMode::default(),
        config_mode_from_wire(PreviewEncodeMode::default())
    );
}

// ---- Todo 9: the live-status report derived from the same resolution ----

/// A session whose graph has no preview branch (no preview server bound) reports
/// NOTHING. "There is no preview encoder" and "the preview encoder is software"
/// are different statements, and only the second one is about an encoder.
#[test]
fn a_session_without_a_preview_branch_reports_no_realized_encoder() {
    init();
    let unspliced = resolve_preview_encode(
        Some(satisfiable()),
        PreviewEncodeMode::Hardware,
        KEY_INT_MAX,
    );
    assert_eq!(unspliced.realized(), None);
    assert!(
        unspliced.attached(true).realized().is_some(),
        "the same resolution DOES report once its branch is in the graph"
    );
}

/// Each taxonomy branch reaches live status intact — the element the platform
/// selected, the element actually built, the ACTIVE mode, and the typed reason
/// they differ.
#[test]
fn every_taxonomy_branch_reaches_live_status_intact() {
    init();

    // (a) no capability: nothing to name, nothing fell back.
    let incapable = resolve_preview_encode(None, PreviewEncodeMode::Hardware, KEY_INT_MAX)
        .attached(true)
        .realized()
        .expect("a spliced branch always reports");
    assert_eq!(incapable.selected_element, None);
    assert_eq!(incapable.realized_element, "x264enc");
    assert_eq!(incapable.mode, PreviewEncodeMode::Software);
    assert_eq!(incapable.fallback_reason, None);

    // software CHOSEN on a capable board: the selected element is still named,
    // which is exactly what lets a consumer keep offering the toggle.
    let chosen = resolve_preview_encode(
        Some(satisfiable()),
        PreviewEncodeMode::Software,
        KEY_INT_MAX,
    )
    .attached(true)
    .realized()
    .expect("a spliced branch always reports");
    assert_eq!(chosen.selected_element.as_deref(), Some("x264enc"));
    assert_eq!(chosen.mode, PreviewEncodeMode::Software);
    assert_eq!(chosen.fallback_reason, None);

    // hardware DELIVERED: selected and realized are the same element.
    let delivered = resolve_preview_encode(
        Some(satisfiable()),
        PreviewEncodeMode::Hardware,
        KEY_INT_MAX,
    )
    .attached(true)
    .realized()
    .expect("a spliced branch always reports");
    assert_eq!(delivered.mode, PreviewEncodeMode::Hardware);
    assert_eq!(delivered.selected_element.as_deref(), Some("x264enc"));
    assert_eq!(delivered.realized_element, "x264enc");
    assert_eq!(delivered.fallback_reason, None);

    // (b) factory missing: both names survive, and so does the reason.
    let missing = resolve_preview_encode(
        Some(descriptor("no-such-preview-encoder", "bitrate", "gop", &[])),
        PreviewEncodeMode::Hardware,
        KEY_INT_MAX,
    )
    .attached(true)
    .realized()
    .expect("a spliced branch always reports");
    assert_eq!(
        missing.selected_element.as_deref(),
        Some("no-such-preview-encoder")
    );
    assert_eq!(missing.realized_element, "x264enc");
    assert_eq!(missing.mode, PreviewEncodeMode::Software);
    assert_eq!(
        missing.fallback_reason,
        Some(PreviewEncodeFallback::FactoryMissing)
    );

    // (c) property refused: the property name is what tells an operator their
    // image's plugin is wrong rather than their board.
    let refused = resolve_preview_encode(
        Some(descriptor("x264enc", "bitrate", "no-such-property", &[])),
        PreviewEncodeMode::Hardware,
        KEY_INT_MAX,
    )
    .attached(true)
    .realized()
    .expect("a spliced branch always reports");
    assert_eq!(refused.mode, PreviewEncodeMode::Software);
    assert_eq!(
        refused.fallback_reason,
        Some(PreviewEncodeFallback::PropertyFailure {
            property: "no-such-property".to_string()
        })
    );
}

/// The live report must come from the SESSION's own resolution, not from the
/// engine's next-session answer: a `reload-config` mid-stream must not make live
/// status claim an encoder the running graph does not have.
#[tokio::test]
async fn live_status_reports_the_session_resolution_not_the_next_one() {
    init();
    let engine = Engine::new(Config::default(), HardwareKind::Generic);
    let session_resolution = engine.preview_encode_resolution().attached(true);

    engine
        .reload_config(ReloadConfigParams {
            preview_encode: Some(PreviewEncodeMode::Hardware),
            ..ReloadConfigParams::default()
        })
        .await
        .expect("reload-config ok");

    assert_eq!(
        engine.preview_encode_resolution().requested,
        PreviewEncodeMode::Hardware,
        "the NEXT session was told hardware"
    );
    assert_eq!(
        session_resolution.realized().expect("spliced").mode,
        PreviewEncodeMode::Software,
        "the LIVE session still reports what its own graph was built with"
    );
}
