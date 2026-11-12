//! Encode-tail assembly and GStreamer element/bitrate helpers, extracted from the
//! engine facade (E5, no behavior change).

use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::graph::{
    config_mapping, ElementSpec, Framerate, GraphError, GraphSpec, Overrides, PlatformProfile,
    Resolution, Role, VideoCodec,
};
use cerastream_core::switching::DEFAULT_FAILOVER_TIMEOUT_MS;
use cerastream_hal::platform::{Provider, Slot};
use cerastream_hal::{BitrateUnit, Codec, HardwareKind};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::{ActiveEncode, Event, PreviewEncoderRealized};
use cerastream_ipc::messages::{CompositionLayout, StreamState};

use super::hardware::VIDEO_SWITCH_NAME;
use super::platform_plan::PlatformPlan;
use super::AUDIO_DELAY_ELEMENT;

pub(super) const VIDEO_COMPOSITOR_NAME: &str = "video_compositor";

/// The capsfilter that pins `rgacompositor`'s OUTPUT to the session geometry.
///
/// `rgacompositor` is a `GstVideoAggregator`, and an aggregator fixates its src
/// caps from whatever its sink pads have negotiated SO FAR. When the primary
/// leg has not negotiated by then, the only thing left to fixate against is the
/// pad template — `width=[96,…] height=[64,…]` — so it picks the template
/// MINIMUM and the tail downstream of it is configured for a 96x64 frame.
///
/// That is not cosmetic on this board: the VEPU580 H.265 encoder accepts the
/// 96x64 configuration, starts a hardware task, and never raises its completion
/// interrupt (`RKV_ENC_INT_TIMEOUT_ERROR`); librockchip-mpp's error path then
/// walks an out-of-range buffer index and the whole engine takes a SIGSEGV.
/// Reproduced 6/6 on a Rock 5B+, 2026-09-19.
pub(super) const VIDEO_COMPOSITOR_CAPS_NAME: &str = "video_compositor_caps";

/// The switch-normalized caps every leg is reconciled to. All legs share one caps
/// so a switch never renegotiates the encoder (the ≤2-frame switch contract).
/// Resolution/framerate come from the [`config_mapping`] conversion; absent
/// fields keep the historical `640x480 @ 30/1` defaults.
///
/// The pixel format is the PLATFORM's, not a constant: handing a hardware
/// encoder anything but its native input makes the encoder convert every frame
/// internally, which is what held a 4K59.94 RK3588 capture to single-digit fps.
pub(crate) fn leg_output_caps(overrides: &Overrides, platform: HardwareKind) -> String {
    let format = cerastream_hal::profile(platform)
        .capture_normalization()
        .format();
    let (w, h) = overrides.resolution.map_or((640, 480), Resolution::dims);
    let fraction = overrides.framerate.map_or("30/1", Framerate::fraction);
    format!("video/x-raw,format={format},width={w},height={h},framerate={fraction}")
}

/// The realized encode resolution/framerate as `active_encode` wire values, using
/// the SAME defaults [`leg_output_caps`] bakes into the leg caps (`640x480` @ `30`
/// when unset) so the reported state matches the realized graph exactly. An
/// explicit override goes through the [`config_mapping`] reverse conversions.
pub(crate) fn resolved_encode_wire(overrides: &Overrides) -> (String, f64) {
    let resolution = overrides
        .resolution
        .map_or_else(|| "640x480".to_string(), config_mapping::resolution_to_wire);
    let framerate = overrides
        .framerate
        .map_or(30.0, config_mapping::framerate_to_wire);
    (resolution, framerate)
}

/// Build a session-bearing streaming `Status` carrying the resolved `active_encode`
/// payload (the reporter-of-record contract, Todo 10). Mirrors
/// [`Event::status_with_profile`] but also reports the realized encode state; a
/// bare heartbeat with no active session keeps using [`Event::status`]
/// (`active_encode: None`). `preview_encoder_realized` is the preview branch's
/// own realized encoder and is `None` when the session has no preview branch.
pub(crate) fn streaming_status(
    active_input: Option<String>,
    active_profile: String,
    active_encode: ActiveEncode,
    preview_encoder_realized: Option<PreviewEncoderRealized>,
) -> Event {
    Event::Status {
        seq: 0,
        state: StreamState::Streaming,
        streaming: true,
        active_input,
        active_profile: Some(active_profile),
        buffering: None,
        spooled_bytes: None,
        data_headroom_bytes: None,
        disk_warning: None,
        active_encode: Some(Box::new(active_encode)),
        preview_encoder_realized,
    }
}

/// The encoder's dynamic-bitrate unit, read from the graph builder's named
/// handle: `venc_kbps` ⇒ kbps, `venc_bps` ⇒ bps (the HAL `BitrateProperty`
/// contract — the element name doubles as the unit signal).
pub(crate) fn encoder_bitrate_unit(base: &GraphSpec) -> BitrateUnit {
    let name = base
        .role_index(Role::Encoder)
        .and_then(|i| base.elements[i].name.as_deref());
    match name {
        Some("venc_kbps") => BitrateUnit::KilobitsPerSecond,
        _ => BitrateUnit::BitsPerSecond,
    }
}

/// The encoder's runtime GObject bitrate property name — the *real* element
/// property the bitrate loop `set_property`s each tick. The name and unit remain
/// independently HAL-owned even where multiple encoder families use `bitrate`.
/// Resolved from the HAL [`BitrateProperty`](cerastream_hal::BitrateProperty)
/// (the single source of truth), keyed by the session plan + graph codec.
/// Distinct from the element *instance* name (`venc_bps`/`venc_kbps`) that
/// [`encoder_bitrate_unit`] reads.
pub(crate) fn encoder_bitrate_property(plan: PlatformPlan, video: VideoCodec) -> &'static str {
    let (plan, codec) = match video {
        VideoCodec::H265 => (plan, Codec::H265),
        VideoCodec::H264 => (plan, Codec::H264),
        VideoCodec::X264 => (PlatformPlan::new(HardwareKind::Generic), Codec::H264),
    };
    match plan.provider(Slot::Encode(codec)) {
        Ok(Provider::Element(decl)) => match decl.bitrate {
            Some(bitrate) => bitrate.gobject_property,
            None => unreachable!("every built-in Encode slot declares a bitrate property"),
        },
        _ => unreachable!("every built-in Encode slot declares an element"),
    }
}

pub(crate) fn video_parser_spec(video: VideoCodec) -> ElementSpec {
    match video {
        VideoCodec::X264 | VideoCodec::H264 => {
            ElementSpec::new("h264parse").prop("config-interval", "-1")
        }
        VideoCodec::H265 => ElementSpec::new("h265parse").prop("config-interval", "-1"),
    }
}

/// Assemble the field-driven encode tail: the switcher output feeds the
/// graph-resolved encoder → parser → MPEG-TS mux → program appsink. The encoder
/// element and its rate-control props are taken verbatim from the graph builder
/// (the single encoder authority); only `x264enc` gains `tune=zerolatency`, the
/// live low-latency setting the hand-built terminal always applied.
pub(crate) fn build_encode_tail_spec(
    base: &GraphSpec,
    video: VideoCodec,
) -> Result<GraphSpec, EngineError> {
    let timeout_ns = DEFAULT_FAILOVER_TIMEOUT_MS * 1_000_000;
    let mut switch = ElementSpec::new("fallbackswitch")
        .prop("auto-switch", "false")
        .prop("timeout", timeout_ns.to_string());
    switch.name = Some(VIDEO_SWITCH_NAME.to_string());
    build_video_tail_spec(base, video, switch, None)
}

/// Build the composition variant of [`build_encode_tail_spec`]. The input element
/// differs, and the compositor's output is pinned to the session geometry — see
/// [`VIDEO_COMPOSITOR_CAPS_NAME`]. `fallbackswitch` needs no such pin: it forwards
/// the selected leg's already-pinned caps and invents none of its own.
pub(crate) fn build_composition_tail_spec(
    base: &GraphSpec,
    video: VideoCodec,
    layout: CompositionLayout,
    overrides: &Overrides,
) -> Result<GraphSpec, EngineError> {
    let mut compositor = ElementSpec::new("rgacompositor").prop("layout", layout.as_str());
    compositor.name = Some(VIDEO_COMPOSITOR_NAME.to_string());
    let program_caps = super::composition::composition_caps(
        overrides,
        super::composition::COMPOSITOR_PIXEL_FORMAT,
    );
    build_video_tail_spec(base, video, compositor, Some(program_caps))
}

fn build_video_tail_spec(
    base: &GraphSpec,
    video: VideoCodec,
    input: ElementSpec,
    input_caps: Option<String>,
) -> Result<GraphSpec, EngineError> {
    let enc_idx = base
        .role_index(Role::Encoder)
        .ok_or_else(|| EngineError::Internal("graph builder produced no encoder".to_string()))?;
    let mut encoder = base.elements[enc_idx].clone();
    if encoder.factory == "x264enc" {
        encoder
            .props
            .push(("tune".to_string(), "zerolatency".to_string()));
    }

    let mut tail = GraphSpec::new();
    let input_i = tail.push(input);
    let pinned_i = input_caps.map(|caps| {
        let mut filter = ElementSpec::new("capsfilter").prop("caps", caps);
        filter.name = Some(VIDEO_COMPOSITOR_CAPS_NAME.to_string());
        tail.push(filter)
    });
    let queue_i = tail.push(ElementSpec::new("queue"));
    let enc_i = tail.push(encoder);
    let parse_i = tail.push(video_parser_spec(video));
    let mux_i = tail.push(
        ElementSpec::new("mpegtsmux")
            .prop("alignment", "7")
            .named("mux", Role::Mux),
    );
    let sink_i = tail.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));
    match pinned_i {
        Some(caps_i) => {
            tail.link(input_i, caps_i);
            tail.link(caps_i, queue_i);
        }
        None => tail.link(input_i, queue_i),
    }
    tail.link(queue_i, enc_i);
    tail.link(enc_i, parse_i);
    tail.link(parse_i, mux_i);
    tail.link(mux_i, sink_i);
    Ok(tail)
}

/// Map a graph build/realize failure onto an engine error: an unsupported
/// `(platform, codec)` — e.g. Generic + H.265 — is a typed params reject naming
/// the platform and codec (never a silent H.264 stream), every other realize
/// failure is engine-internal.
pub(crate) fn map_graph_error(
    err: GraphError,
    profile: PlatformProfile,
    video: VideoCodec,
) -> EngineError {
    match err {
        GraphError::UnsupportedSource { .. } | GraphError::Unsupported(_) => {
            EngineError::ParamsInvalid(format!(
                "platform '{}' has no {} encode path",
                profile.as_str(),
                video_codec_label(video)
            ))
        }
        other => EngineError::Internal(format!("graph realize: {other}")),
    }
}

pub(crate) fn video_codec_label(video: VideoCodec) -> &'static str {
    match video {
        VideoCodec::X264 | VideoCodec::H264 => "h264",
        VideoCodec::H265 => "h265",
    }
}

pub(crate) fn make(factory: &str) -> Result<gst::Element, EngineError> {
    if gst::ElementFactory::find(factory).is_none() {
        return Err(EngineError::Internal(format!(
            "required GStreamer element '{factory}' is not installed"
        )));
    }
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|e| EngineError::Internal(format!("build '{factory}': {e}")))
}

/// [`make`] honoring a spec's `name`, applied BEFORE the element is added to any
/// bin — `gst_object_set_name` fails on a parented object, so this is the only
/// window. Capture legs rely on it to carry their leg-scoped, bus-error-attributable
/// names (`engine::capture_rebind::bus_error`).
pub(crate) fn make_from_spec(spec: &ElementSpec) -> Result<gst::Element, EngineError> {
    let element = make(&spec.factory)?;
    if let Some(name) = &spec.name {
        element
            .set_property_checked("name", name.as_str())
            .map_err(property_error)?;
    }
    Ok(element)
}

pub(crate) fn link(from: &gst::Element, to: &gst::Element) -> Result<(), EngineError> {
    from.link(to)
        .map_err(|e| EngineError::Internal(format!("link {} -> {}: {e}", from.name(), to.name())))
}

/// Set the encoder's bitrate, honoring the HAL's per-element unit (`x264enc` reads
/// Kbps; the hardware encoders read bps) and its HAL-owned GObject property name
/// (see [`encoder_bitrate_property`]).
pub(crate) fn set_encoder_bitrate(
    encoder: &gst::Element,
    property: &str,
    unit: BitrateUnit,
    target_kbps: u32,
) -> Result<(), EngineError> {
    let value = match unit {
        BitrateUnit::KilobitsPerSecond => target_kbps,
        BitrateUnit::BitsPerSecond => target_kbps.saturating_mul(1000),
    };
    encoder
        .set_property_checked(property, value)
        .map_err(property_error)
}

/// Read the encoder's CURRENT target back in Kbps, through the property name and
/// unit the HAL resolved for it. Every bounds change that must re-clamp the
/// running encode rather than jump it goes through this.
pub(crate) fn encoder_bitrate_kbps(
    encoder: &gst::Element,
    property: &str,
    unit: BitrateUnit,
) -> u32 {
    let raw = encoder.property::<u32>(property);
    match unit {
        BitrateUnit::KilobitsPerSecond => raw,
        BitrateUnit::BitsPerSecond => raw / 1000,
    }
}

/// Floor an encoder bitrate so it is never driven to 0: the balancer rounds down
/// to 100 Kbps, so a sub-floor target rounds to 0, and `set_property("bitrate", 0)`
/// stalls x264enc. Honor `min_kbps`, but never below 1 Kbps.
pub(crate) fn floor_bitrate_kbps(target_kbps: u32, min_kbps: u32) -> u32 {
    target_kbps.max(min_kbps).max(1)
}

pub(crate) fn clamp_audio_delay_ms(delay_ms: u32) -> u32 {
    delay_ms.min(cerastream_ipc::constants::AUDIO_DELAY_MAX_MS)
}

/// Apply the A/V-sync audio delay live by shifting the `a_delay` identity's
/// buffer timestamps (`ts-offset`, in nanoseconds). A no-op when the active graph
/// has no audio-delay element (e.g. the generic test-pattern profile).
pub(crate) fn set_audio_delay(pipeline: &gst::Pipeline, delay_ms: u32) -> Result<(), EngineError> {
    if let Some(a_delay) = pipeline.by_name(AUDIO_DELAY_ELEMENT) {
        a_delay
            .set_property_checked("ts-offset", i64::from(delay_ms) * 1_000_000)
            .map_err(property_error)?;
    }
    Ok(())
}

/// Signed variant of [`set_audio_delay`] for the start-path `AudioConfig.delay_ms`:
/// a negative `ts-offset` (i64 ns) shifts audio earlier. No-op without an
/// `a_delay` element, same as its sibling.
pub(crate) fn set_audio_delay_signed(
    pipeline: &gst::Pipeline,
    delay_ms: i32,
) -> Result<(), EngineError> {
    if let Some(a_delay) = pipeline.by_name(AUDIO_DELAY_ELEMENT) {
        a_delay
            .set_property_checked("ts-offset", i64::from(delay_ms) * 1_000_000)
            .map_err(property_error)?;
    }
    Ok(())
}

pub(crate) fn property_error(error: cerastream_core::graph::GraphError) -> EngineError {
    EngineError::Internal(error.to_string())
}

#[cfg(test)]
#[path = "tests/property_writes.rs"]
mod property_writes;

pub(crate) fn codec_str(codec: Codec) -> &'static str {
    match codec {
        Codec::H265 => "h265",
        Codec::H264 => "h264",
    }
}

pub(crate) fn bitrate_unit_str(unit: BitrateUnit) -> &'static str {
    match unit {
        BitrateUnit::BitsPerSecond => "bps",
        BitrateUnit::KilobitsPerSecond => "kbps",
    }
}
