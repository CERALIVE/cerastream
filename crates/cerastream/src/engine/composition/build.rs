use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_core::graph::{Overrides, VideoCodec};
use cerastream_core::sources::{DiscoveredDevice, InputKind};
use cerastream_core::switching::{SwitchEngine, SwitchPolicy, DEFAULT_FAILOVER_TIMEOUT_MS};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::CompositionConfig;

use super::{
    composition_caps, composition_capture_unavailable, CompositionInputs, CompositionSelection,
    CompositionSession, COMPOSITION_FLOOR_BLACK_CAPS_NAME, COMPOSITION_FLOOR_SWITCH_NAME,
    COMPOSITOR_PIXEL_FORMAT, FLOOR_BLACK_PRIORITY, FLOOR_PRIMARY_PRIORITY, PRIMARY_PAD_INDEX,
    SECONDARY_PAD_INDEX, SECONDARY_PIXEL_FORMAT,
};
use crate::engine::capture::resolve::active_capture_kind;
use crate::engine::capture::source_mode::{resolve_source_mode, SourceModeClass};
use crate::engine::capture::{
    capture_input_codec_token, resolve_input_kind, CaptureIntent, CaptureLegBuild, CaptureLegTarget,
};
use crate::engine::capture_rebind::{CaptureRebindCtx, ProbedCaptureLeg, START_PROBE_TIMEOUT};
use crate::engine::capture_resilience::OwnedCaptureLegBuild;
use crate::engine::devices::CaptureFamily;
use crate::engine::encode::{link, make, property_error};
use crate::engine::held_devices::held_for;
use crate::engine::session::ResolvedEncode;
use crate::engine::{Engine, Leg, SwitchMetrics};

impl Engine {
    pub(in crate::engine) fn build_composition_inputs(
        &self,
        pipeline: &gst::Pipeline,
        compositor: gst::Element,
        config: &CompositionConfig,
        selection: CompositionSelection,
        resolved: &ResolvedEncode,
        input_mode: Option<CaptureFamily>,
    ) -> Result<CompositionInputs, EngineError> {
        let primary_caps = composition_caps(&resolved.overrides, COMPOSITOR_PIXEL_FORMAT);
        let secondary_caps = composition_caps(&resolved.overrides, SECONDARY_PIXEL_FORMAT);
        let floor = build_composition_floor(pipeline, &compositor, &primary_caps)?;
        let primary_build = CaptureLegBuild {
            out_caps: &primary_caps,
            intent: resolved.intent,
            selected: Some(&selection.primary.id),
            overrides: &resolved.overrides,
            platform: self.platform,
            video: resolved.video,
            input_mode,
        };
        let secondary_overrides =
            secondary_source_overrides(&selection.secondary, &resolved.overrides, resolved.video);
        let secondary_build = CaptureLegBuild {
            out_caps: &secondary_caps,
            intent: CaptureIntent::Auto,
            selected: Some(&selection.secondary.id),
            overrides: &secondary_overrides,
            platform: self.platform,
            video: resolved.video,
            input_mode: None,
        };
        // The primary now re-splices onto the FLOOR's own request pad (an
        // ordinary `Switch` target, priority 0) rather than the compositor's
        // `sink_0` directly — see `build_composition_floor`. The secondary stays
        // an overlay on the compositor exactly as before; the floor never touches
        // it.
        let primary_target = CaptureLegTarget::Switch(floor);
        let secondary_target = CaptureLegTarget::Compositor {
            element: compositor.clone(),
            pad_index: SECONDARY_PAD_INDEX,
            alpha: config.alpha,
        };

        let mut legs = Vec::with_capacity(2);
        let primary = match self.realize_capture_leg_probed(
            pipeline,
            &primary_target,
            &primary_build,
            &selection.primary,
            FLOOR_PRIMARY_PRIORITY,
            START_PROBE_TIMEOUT,
        )? {
            ProbedCaptureLeg::Playable(primary) => primary,
            ProbedCaptureLeg::Unavailable(cause) => {
                return Err(composition_capture_unavailable(
                    &selection.primary.id,
                    cause,
                ));
            }
        };
        legs.push(Leg {
            id: selection.primary.id.clone(),
            sink_pad: primary.sink_pad,
            elements: primary.elements,
            is_capture: true,
            held_device: held_for(&primary_build, &selection.primary),
            source_mode: None,
        });

        let mut degraded_inputs = Vec::new();
        let mut capture_causes = BTreeMap::new();
        match self.realize_capture_leg_probed(
            pipeline,
            &secondary_target,
            &secondary_build,
            &selection.secondary,
            SECONDARY_PAD_INDEX as usize,
            START_PROBE_TIMEOUT,
        )? {
            ProbedCaptureLeg::Playable(secondary) => legs.push(Leg {
                id: selection.secondary.id.clone(),
                sink_pad: secondary.sink_pad,
                elements: secondary.elements,
                is_capture: true,
                held_device: held_for(&secondary_build, &selection.secondary),
                source_mode: None,
            }),
            ProbedCaptureLeg::Unavailable(cause) => {
                degraded_inputs.push(selection.secondary.id.clone());
                capture_causes.insert(selection.secondary.id.clone(), cause);
            }
        }

        let mut capture_targets = BTreeMap::new();
        capture_targets.insert(selection.primary.id.clone(), primary_target);
        capture_targets.insert(selection.secondary.id.clone(), secondary_target);
        let rebind = CaptureRebindCtx::for_routes(
            vec![
                (
                    selection.primary.clone(),
                    OwnedCaptureLegBuild::from_build(&primary_build),
                ),
                (
                    selection.secondary.clone(),
                    OwnedCaptureLegBuild::from_build(&secondary_build),
                ),
            ],
            capture_causes,
        );
        let mut switch_engine = SwitchEngine::new(SwitchPolicy::default());
        for leg in &legs {
            switch_engine
                .add_source(&leg.id)
                .and_then(|_| switch_engine.pre_rolled(&leg.id))
                .map_err(|error| {
                    EngineError::Internal(format!("composition source setup: {error}"))
                })?;
        }
        let active = selection.primary.id.clone();
        switch_engine
            .switch_to(&active)
            .map_err(|error| EngineError::Internal(format!("composition primary: {error}")))?;
        let input_codec = active_capture_kind(
            &primary_build,
            std::slice::from_ref(&selection.primary),
            &[],
        )
        .and_then(|kind| capture_input_codec_token(&kind));

        Ok(CompositionInputs {
            session: CompositionSession::new(compositor, active.clone(), config.clone()),
            legs,
            capture_targets,
            degraded_inputs,
            rebind,
            active,
            input_codec,
            switch_engine,
            metrics: Arc::new(Mutex::new(SwitchMetrics::default())),
        })
    }
}

fn secondary_source_overrides(
    device: &DiscoveredDevice,
    requested: &Overrides,
    video: VideoCodec,
) -> Overrides {
    let media_type = resolve_input_kind(CaptureIntent::Auto, device, requested, video)
        .ok()
        .and_then(|kind| match kind {
            InputKind::UvcH265 { .. } => Some("video/x-h265"),
            InputKind::UvcH264 { .. } => Some("video/x-h264"),
            InputKind::Mjpeg { .. } => Some("image/jpeg"),
            InputKind::HdmiV4l2 { .. } | InputKind::Camlink { .. } => Some("video/x-raw"),
            InputKind::RtmpLocalhost
            | InputKind::SrtIngest { .. }
            | InputKind::TestPattern { .. }
            | InputKind::Audio { .. } => None,
        });
    let Some(media_type) = media_type else {
        return requested.clone();
    };
    let mode = resolve_source_mode(device, media_type, requested);
    match mode.class {
        SourceModeClass::Unusable => requested.clone(),
        SourceModeClass::Native
        | SourceModeClass::Retimed
        | SourceModeClass::Rescaled
        | SourceModeClass::RetimedRescaled => Overrides {
            resolution: requested.resolution.map(|_| mode.resolution),
            framerate: requested.framerate.map(|_| mode.framerate),
            ..requested.clone()
        },
    }
}

/// Build the in-graph black primary floor's SWITCH half (todo 11a): a
/// `fallbackswitch` spliced into the compositor's `sink_0`, `auto-switch=true`
/// so the element itself moves to its black pad the instant the primary
/// starves — BEFORE the compositor can refuse a frame and flush every sink pad
/// (see `AGENTS.md` "THE COMPOSITOR'S OUTPUT IS PINNED" and "A COMPOSITION
/// PRIMARY LOSS IS ONE FAULT"). Returns the floor element; the caller
/// re-targets the primary capture leg onto it instead of the compositor
/// directly, and separately attaches the black leg
/// ([`attach_composition_floor_black_leg`]) — split apart because the switch
/// half needs only `fallbackswitch` (portable, host-testable), while the black
/// leg needs the RK3588-only `rgaconvert` plugin.
pub(crate) fn build_composition_floor_switch(
    pipeline: &gst::Pipeline,
    compositor: &gst::Element,
) -> Result<gst::Element, EngineError> {
    let floor = make("fallbackswitch")?;
    floor
        .set_property_checked("name", COMPOSITION_FLOOR_SWITCH_NAME)
        .map_err(property_error)?;
    floor
        .set_property_checked("auto-switch", true)
        .map_err(property_error)?;
    let timeout_ns = DEFAULT_FAILOVER_TIMEOUT_MS * 1_000_000;
    floor
        .set_property_checked("timeout", timeout_ns)
        .map_err(property_error)?;
    pipeline
        .add(&floor)
        .map_err(|e| EngineError::Internal(format!("add composition floor switch: {e}")))?;

    let compositor_pad = compositor
        .request_pad_simple(&format!("sink_{PRIMARY_PAD_INDEX}"))
        .ok_or_else(|| {
            EngineError::Internal("rgacompositor denied the primary request pad".to_string())
        })?;
    let floor_src = floor.static_pad("src").ok_or_else(|| {
        EngineError::Internal("composition floor switch has no src pad".to_string())
    })?;
    floor_src.link(&compositor_pad).map_err(|e| {
        EngineError::Internal(format!("link composition floor into compositor: {e}"))
    })?;

    Ok(floor)
}

/// The floor's black composition-standby leg's SHAPE: `videotestsrc
/// pattern=black` → `rgaconvert` → explicit `video/x-raw(memory:DMABuf)` caps
/// EQUAL to the primary's own caps, so `rgaconvert` allocates its OWN pool
/// rather than waiting on an allocation proposal that only reaches the active
/// program switch input (`cerastream/docs/notes/capture-dmabuf-allocation.md:116`,
/// `engine/build.rs:481-484`). Pure `ElementSpec` data, exactly like the
/// primary/secondary leg specs above (`graph::build_capture_leg`) — it names
/// the RK3588-only `rgaconvert` factory without looking it up, so its SHAPE is
/// host-testable without the plugin installed. Element 1 (`rgaconvert`) is
/// where [`attach_composition_floor_black_leg`] stamps the pipeline-clock
/// timestamp probe.
pub(crate) fn composition_floor_black_leg_spec(
    primary_caps: &str,
) -> cerastream_core::graph::GraphSpec {
    use cerastream_core::graph::{ElementSpec, GraphSpec};
    let mut spec = GraphSpec::new();
    let src = spec.push(
        ElementSpec::new("videotestsrc")
            .prop("is-live", "true")
            .prop("pattern", "black"),
    );
    let convert = spec.push(ElementSpec::new("rgaconvert"));
    let mut caps_spec = ElementSpec::new("capsfilter").prop("caps", primary_caps);
    caps_spec.name = Some(COMPOSITION_FLOOR_BLACK_CAPS_NAME.to_string());
    let caps = spec.push(caps_spec);
    spec.link(src, convert);
    spec.link(convert, caps);
    spec
}

/// Realize [`composition_floor_black_leg_spec`] into `pipeline` and splice its
/// tail onto the floor's black (lower-priority) request pad. Timestamped from
/// the pipeline clock exactly like every other synthetic leg on this branch
/// (`pipeline::build_leg`'s videorate-sink probe) — there is no `videorate` in
/// this leg, so the probe sits on `rgaconvert`'s sink pad instead, the same
/// "before the next caps-pinned stage" position.
fn attach_composition_floor_black_leg(
    pipeline: &gst::Pipeline,
    floor: &gst::Element,
    primary_caps: &str,
) -> Result<(), EngineError> {
    let spec = composition_floor_black_leg_spec(primary_caps);
    let convert_factory = realize_factory_name(&spec.elements[1].factory);
    let mut elements: Vec<gst::Element> = Vec::with_capacity(spec.elements.len());
    for (index, element_spec) in spec.elements.iter().enumerate() {
        let element = make(realize_factory_name(&element_spec.factory))?;
        if let Some(name) = &element_spec.name {
            element
                .set_property_checked("name", name.as_str())
                .map_err(property_error)?;
        }
        if index == 2 {
            // The capsfilter: realized against `realize_caps`, which strips the
            // DMA-BUF memory token ONLY behind the same test-only substitution
            // `realize_factory_name` makes — `videoconvert` cannot produce
            // DMA-BUF memory, and this path never reaches `#[cfg(not(test))]`.
            let caps =
                gst::Caps::from_str(&realize_caps(convert_factory, primary_caps)).map_err(|e| {
                    EngineError::Internal(format!(
                        "composition floor black leg caps '{primary_caps}': {e}"
                    ))
                })?;
            element
                .set_property_checked("caps", &caps)
                .map_err(property_error)?;
        } else {
            cerastream_core::graph::properties::apply_properties(&element, element_spec)
                .map_err(property_error)?;
        }
        pipeline.add(&element).map_err(|e| {
            EngineError::Internal(format!("add composition floor black leg element: {e}"))
        })?;
        elements.push(element);
    }
    for edge in &spec.links {
        link(&elements[edge.from], &elements[edge.to])?;
    }

    let clock = pipeline.downgrade();
    elements[1]
        .static_pad("sink")
        .ok_or_else(|| {
            EngineError::Internal("composition floor black rgaconvert has no sink pad".to_string())
        })?
        .add_probe(gst::PadProbeType::BUFFER, move |pad, probe| {
            let timestamp = clock.upgrade().and_then(|pipeline| {
                let now = pipeline.current_running_time()?;
                let event = pad.sticky_event::<gst::event::Segment>(0)?;
                event
                    .segment()
                    .downcast_ref::<gst::ClockTime>()?
                    .position_from_running_time(now)
            });
            if let (Some(timestamp), Some(buffer)) = (timestamp, probe.buffer_mut()) {
                let buffer = buffer.make_mut();
                buffer.set_pts(timestamp);
                buffer.set_dts(gst::ClockTime::NONE);
            }
            gst::PadProbeReturn::Ok
        });

    let sink_pad = floor.request_pad_simple("sink_%u").ok_or_else(|| {
        EngineError::Internal(
            "fallbackswitch denied the composition floor's black sink pad".to_string(),
        )
    })?;
    sink_pad
        .set_property_checked(
            "priority",
            u32::try_from(FLOOR_BLACK_PRIORITY).unwrap_or(u32::MAX),
        )
        .map_err(property_error)?;
    let tail = elements
        .last()
        .ok_or_else(|| EngineError::Internal("composition floor black leg is empty".to_string()))?;
    let tail_src = tail.static_pad("src").ok_or_else(|| {
        EngineError::Internal("composition floor black capsfilter has no src pad".to_string())
    })?;
    tail_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link composition floor black leg: {e}")))?;
    Ok(())
}

/// The real factory `composition_floor_black_leg_spec` names, EXCEPT in a test
/// build on a host with no `rgaconvert` plugin, where `rgaconvert` substitutes
/// `videoconvert` — the same host-testability trade `capture_resilience_tests::
/// realize_fake_playable` makes for capture legs. `#[cfg(not(test))]` never
/// substitutes anything: the shipped binary keeps the hard RK3588
/// `no_silicon_converter` refusal with no software pixel path.
fn realize_factory_name(factory: &str) -> &str {
    #[cfg(test)]
    if factory == "rgaconvert" && gst::ElementFactory::find("rgaconvert").is_none() {
        return "videoconvert";
    }
    factory
}

/// The caps to realize the black leg's capsfilter with, given which converter
/// factory [`realize_factory_name`] resolved: `primary_caps` verbatim for the
/// real `rgaconvert`, or the same caps with the DMA-BUF memory feature
/// stripped for the test-only `videoconvert` substitute (which cannot produce
/// DMA-BUF memory at all).
fn realize_caps(convert_factory: &str, primary_caps: &str) -> String {
    if convert_factory == "rgaconvert" {
        primary_caps.to_string()
    } else {
        primary_caps.replace("(memory:DMABuf)", "")
    }
}

/// Build the in-graph black primary floor (todo 11a): the switch half plus its
/// black leg. See [`build_composition_floor_switch`] for why they are split.
fn build_composition_floor(
    pipeline: &gst::Pipeline,
    compositor: &gst::Element,
    primary_caps: &str,
) -> Result<gst::Element, EngineError> {
    let floor = build_composition_floor_switch(pipeline, compositor)?;
    attach_composition_floor_black_leg(pipeline, &floor, primary_caps)?;
    Ok(floor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_core::graph::{Framerate, Resolution, VideoCodec};
    use cerastream_core::sources::{CapsEntry, DiscoveredDevice, SourceSpec};

    #[test]
    fn composition_secondary_source_caps_use_both_resolved_axes() {
        let device =
            DiscoveredDevice::video("1080p camera", "/dev/video1").with_caps_entries(vec![
                CapsEntry::new("image/jpeg")
                    .dims(1920, 1080)
                    .framerate("25/1"),
            ]);
        let requested = Overrides {
            resolution: Some(Resolution::P2160),
            framerate: Some(Framerate::F30),
            ..Overrides::default()
        };
        let secondary = secondary_source_overrides(&device, &requested, VideoCodec::H265);
        let kind = resolve_input_kind(CaptureIntent::Auto, &device, &secondary, VideoCodec::H265)
            .expect("MJPEG source resolves");
        let spec = SourceSpec::build(kind);
        let source_caps = spec
            .elements
            .iter()
            .find(|element| element.factory == "capsfilter")
            .and_then(|element| element.props.iter().find(|(key, _)| key == "caps"))
            .map(|(_, value)| value.as_str())
            .expect("source capsfilter");
        assert!(
            source_caps.contains("width=1920,height=1080"),
            "{source_caps}"
        );
        assert!(source_caps.contains("framerate=25/1"), "{source_caps}");
        assert_eq!(requested.resolution, Some(Resolution::P2160));
        assert_eq!(requested.framerate, Some(Framerate::F30));
    }
}
