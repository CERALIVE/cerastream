use std::collections::BTreeMap;
use std::sync::Arc;

use gstreamer as gst;
use parking_lot::Mutex;

use cerastream_core::graph::Overrides;
use cerastream_core::switching::{SwitchEngine, SwitchPolicy};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::CompositionConfig;

use super::{
    composition_caps, composition_capture_unavailable, secondary_source_framerate,
    CompositionInputs, CompositionSelection, CompositionSession, COMPOSITOR_PIXEL_FORMAT,
    PRIMARY_PAD_INDEX, SECONDARY_PAD_INDEX, SECONDARY_PIXEL_FORMAT,
};
use crate::engine::capture::resolve::active_capture_kind;
use crate::engine::capture::{
    capture_input_codec_token, CaptureIntent, CaptureLegBuild, CaptureLegTarget,
};
use crate::engine::capture_rebind::{CaptureRebindCtx, ProbedCaptureLeg, START_PROBE_TIMEOUT};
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
        let primary_caps = composition_caps(&resolved.overrides, COMPOSITOR_PIXEL_FORMAT);
        let secondary_caps = composition_caps(&resolved.overrides, SECONDARY_PIXEL_FORMAT);
        let primary_build = CaptureLegBuild {
            out_caps: &primary_caps,
            intent: resolved.intent,
            selected: Some(&selection.primary.id),
            overrides: &resolved.overrides,
            platform: self.platform,
            video: resolved.video,
            input_mode,
        };
        let secondary_overrides = Overrides {
            framerate: secondary_source_framerate(&selection.secondary, &resolved.overrides),
            ..resolved.overrides.clone()
        };
        let secondary_build = CaptureLegBuild {
            out_caps: &secondary_caps,
            intent: CaptureIntent::Auto,
            selected: Some(&selection.secondary.id),
            overrides: &secondary_overrides,
            platform: self.platform,
            video: resolved.video,
            input_mode: None,
        };
        let primary_target = CaptureLegTarget::Compositor {
            element: compositor.clone(),
            pad_index: PRIMARY_PAD_INDEX,
            alpha: None,
        };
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
            PRIMARY_PAD_INDEX as usize,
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
