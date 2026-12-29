//! Builds the additive `CaptureStatus` IPC block (Todo 3's wire type) from live
//! session state (Todo 7). Composition has its own projection; passthrough
//! reports its live capture identity until an internal suspend replaces it.

use std::time::UNIX_EPOCH;

use cerastream_core::graph::config_mapping::framerate_to_wire;
use cerastream_ipc::events::{ActiveSourceMode, CaptureState, CaptureStatus, DegradedInput};

use super::capture::source_mode::SourceModeClass;
use super::capture::{capture_intent_from_pipeline, network_leg};
use super::{Session, SessionMode, STANDBY_LEG_ID};

impl Session {
    pub(crate) fn capture_status(&self) -> Option<CaptureStatus> {
        if self.mode == SessionMode::Passthrough {
            return Some(CaptureStatus {
                state: CaptureState::Normal,
                live_inputs: vec![self.active.clone()],
                degraded_inputs: Vec::new(),
                standby_since_ms: None,
                network_auto_resume: None,
                suspension: self.capture_suspension.clone(),
                transition: None,
                active_source: None,
                retime: None,
                failover_rate_policy: self.failover_rate_policy,
            });
        }
        if self.mode != SessionMode::Transcode
            || (self.rebind.is_none() && self.srt.is_none() && self.active != STANDBY_LEG_ID)
        {
            return None;
        }
        let state = if self.active == STANDBY_LEG_ID {
            CaptureState::Standby
        } else if self.cameras.has_lost() {
            CaptureState::Degraded
        } else {
            CaptureState::Normal
        };
        let live_inputs = self
            .legs
            .iter()
            .filter(|leg| leg.is_capture && leg.id != STANDBY_LEG_ID)
            .map(|leg| leg.id.clone())
            .collect();
        let lost = self.cameras.lost().into_iter();
        let degraded_inputs = lost
            .map(|input_id| DegradedInput {
                cause: self
                    .rebind
                    .as_ref()
                    .and_then(|ctx| ctx.capture_causes.get(&input_id).copied()),
                input_id,
            })
            .collect();
        let standby_since_ms = self.standby_since.and_then(|since| {
            since
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|elapsed| elapsed.as_millis() as u64)
        });
        Some(CaptureStatus {
            state,
            live_inputs,
            degraded_inputs,
            standby_since_ms,
            network_auto_resume: self.network_auto_resume(),
            suspension: self.capture_suspension.clone(),
            transition: None,
            active_source: self.active_source_mode(),
            retime: self.retime.clone(),
            failover_rate_policy: self.failover_rate_policy,
        })
    }

    /// An SRT input is rebuilt until its publisher returns. An RTMP one that black covers
    /// returns once it plays again; an ended one stays ended.
    fn network_auto_resume(&self) -> Option<bool> {
        if self.active != STANDBY_LEG_ID {
            return None;
        }
        if self.srt.is_some() {
            return Some(true);
        }
        let intent = capture_intent_from_pipeline(&self.active_profile).ok()?;
        network_leg(intent).map(|_| self.covered().is_some())
    }

    /// The active leg's real source mode, when it is a real capture leg. Absent
    /// for standby, synthetic and network legs (none of which carry a
    /// [`super::capture::source_mode::SourceMode`]).
    pub(super) fn active_source_mode(&self) -> Option<ActiveSourceMode> {
        let leg = self.legs.iter().find(|leg| leg.id == self.active)?;
        if !leg.is_capture {
            return None;
        }
        if self.cameras.program_output
            || self
                .rebind
                .as_ref()
                .and_then(|ctx| ctx.builds.get(&leg.id))
                .and_then(|b| b.leg_build().overrides.camera.as_ref())
                .is_some()
        {
            let (width, height, framerate) = super::session_switch::negotiated_capture_mode(leg)?;
            return Some(ActiveSourceMode {
                input_id: leg.id.clone(),
                width,
                height,
                framerate,
                retimed: (framerate - self.encode_framerate).abs() > 0.01,
                rescaled: self.encode_resolution != format!("{width}x{height}"),
            });
        }
        let mode = leg.source_mode?;
        // The plan never exceeds the session, but an HDMI signal can. It says what the input
        // falls short of, and stands in for the size until the source has negotiated.
        let (width, height, framerate) = super::session_switch::negotiated_capture_mode(leg)
            .unwrap_or_else(|| {
                let (width, height) = mode.resolution.dims();
                (width, height, framerate_to_wire(mode.framerate))
            });
        // A backup opened at a mode of its own has no class. A 4:3 size counts by its lines.
        let builds = self.rebind.as_ref().map(|ctx| &ctx.builds);
        let build = builds.and_then(|builds| builds.get(&leg.id));
        let backup = build.is_some_and(|own| own.leg_build().selected != Some(leg.id.as_str()));
        let own = backup && mode.class == SourceModeClass::Unusable;
        let slower = own && framerate < framerate_to_wire(mode.framerate) - 0.01;
        let smaller = own && height < mode.resolution.dims().1;
        Some(ActiveSourceMode {
            input_id: leg.id.clone(),
            width,
            height,
            framerate,
            retimed: slower
                || matches!(
                    mode.class,
                    SourceModeClass::Retimed | SourceModeClass::RetimedRescaled
                ),
            rescaled: smaller
                || matches!(
                    mode.class,
                    SourceModeClass::Rescaled | SourceModeClass::RetimedRescaled
                ),
        })
    }
}
