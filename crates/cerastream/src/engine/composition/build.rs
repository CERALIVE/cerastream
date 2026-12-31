use std::collections::BTreeMap;
use std::sync::Arc;

use gstreamer as gst;
use parking_lot::Mutex;

use cerastream_core::graph::{Overrides, VideoCodec};
use cerastream_core::sources::DiscoveredDevice;
use cerastream_core::switching::{SwitchEngine, SwitchPolicy};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::CompositionConfig;

use super::{
    composition_caps, composition_capture_unavailable, CompositionInputs, CompositionSelection,
    CompositionSession, COMPOSITOR_PIXEL_FORMAT, PRIMARY_PAD_INDEX, SECONDARY_PAD_INDEX,
    SECONDARY_PIXEL_FORMAT,
};
use crate::engine::capture::resolve::{active_capture_kind, is_for_another};
use crate::engine::capture::source_mode::{at_any_rate, resolve_source_mode};
use crate::engine::capture::{
    capture_input_codec_token, orientation, resolve_input_kind, CaptureIntent, CaptureLegBuild,
    CaptureLegTarget,
};
use crate::engine::capture_rebind::{CaptureProbe, CaptureRebindCtx, ProbedCaptureLeg};
use crate::engine::capture_resilience::OwnedCaptureLegBuild;
use crate::engine::devices::CaptureFamily;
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
        let primary_caps = composition_caps(resolved.output, COMPOSITOR_PIXEL_FORMAT);
        let secondary_caps = composition_caps(resolved.output, SECONDARY_PIXEL_FORMAT);
        let primary_route = CaptureLegBuild {
            out_caps: &primary_caps,
            intent: resolved.intent,
            selected: Some(&selection.primary.id),
            overrides: &resolved.requested,
            plan: self.plan,
            video: resolved.video,
            input_mode,
        };
        // One that the settings were not chosen for opens like an inset ([`Session::leads_as_it_is`]).
        let own_mode = self.inner.lock().rebuild.program_output()
            || is_for_another(&resolved.requested, &selection.primary);
        let source = primary_route.for_output(&selection.primary, own_mode);
        let (overrides, source_mode) = source.per_device(&selection.primary);
        let primary_build = source.with(&overrides);
        // The route pins the camera's identity, not its mode. Keep the stream
        // ceilings for future opens, not the current camera's size and rate.
        let route = CaptureLegBuild {
            out_caps: &secondary_caps,
            intent: CaptureIntent::Auto,
            selected: None,
            overrides: &resolved.overrides,
            plan: self.plan,
            video: resolved.video,
            input_mode: None,
        };
        let secondary = route.secondary_build(&selection.secondary);
        let secondary_build = secondary.leg_build();
        let frame = resolved.output.size;
        let primary_target = CaptureLegTarget::Compositor {
            element: compositor.clone(),
            pad_index: PRIMARY_PAD_INDEX,
            alpha: None,
            rectangle: super::geometry::pad_rectangle(config, PRIMARY_PAD_INDEX, frame),
        };
        let secondary_target = CaptureLegTarget::Compositor {
            element: compositor.clone(),
            pad_index: SECONDARY_PAD_INDEX,
            alpha: config.alpha,
            rectangle: super::geometry::pad_rectangle(config, SECONDARY_PAD_INDEX, frame),
        };

        let owner = resolved.capture_release();
        // The primary is the camera a live change of size or rate puts on air.
        let editing =
            selection.primary.usb_attachment.is_some() && self.inner.lock().editing_output();
        let primary_probe = if editing {
            CaptureProbe::OutputEdit(owner)
        } else {
            CaptureProbe::Start(owner)
        };
        let mut legs = Vec::with_capacity(2);
        let primary = match self.realize_capture_leg_probed(
            pipeline,
            &primary_target,
            &primary_build,
            &selection.primary,
            PRIMARY_PAD_INDEX as usize,
            primary_probe,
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
            source_mode,
        });

        let mut degraded_inputs = Vec::new();
        let mut capture_causes = BTreeMap::new();
        match self.realize_capture_leg_probed(
            pipeline,
            &secondary_target,
            &secondary_build,
            &selection.secondary,
            SECONDARY_PAD_INDEX as usize,
            CaptureProbe::Start(owner),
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
        let (rebind, cameras) = CaptureRebindCtx::for_routes(
            vec![
                (
                    selection.primary.clone(),
                    OwnedCaptureLegBuild::from_build(&primary_route),
                ),
                (
                    selection.secondary.clone(),
                    OwnedCaptureLegBuild::from_build(&route),
                ),
            ],
            capture_causes,
            &degraded_inputs,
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
            cameras,
            rebind,
            active,
            input_codec,
            switch_engine,
            metrics: Arc::new(Mutex::new(SwitchMetrics::default())),
        })
    }
}

impl CaptureLegBuild<'_> {
    pub(in crate::engine) fn secondary_build(
        &self,
        device: &DiscoveredDevice,
    ) -> OwnedCaptureLegBuild {
        let overrides = secondary_source_overrides(device, self.overrides, self.video);
        OwnedCaptureLegBuild::from_build(&CaptureLegBuild {
            overrides: &overrides,
            ..*self
        })
    }
}

fn secondary_source_overrides(
    device: &DiscoveredDevice,
    requested: &Overrides,
    video: VideoCodec,
) -> Overrides {
    // Only USB cameras need a source filter. HDMI reads its signal at probe time.
    let media = resolve_input_kind(CaptureIntent::Auto, device, requested, video)
        .ok()
        .and_then(|kind| orientation::media(&kind));
    let Some(media) = media else {
        return requested.clone();
    };
    let mode = resolve_source_mode(device, media, &at_any_rate(requested));
    Overrides {
        resolution: requested.resolution.map(|_| mode.resolution),
        framerate: requested.framerate.map(|_| mode.framerate),
        ..requested.clone()
    }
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
