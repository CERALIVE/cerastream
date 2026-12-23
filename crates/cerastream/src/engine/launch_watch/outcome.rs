use super::*;
use crate::engine::{
    authority::CutIn,
    change_policy::{
        ChangeDeadlines, REASON_GATE_TIMEOUT, REASON_NO_CAMERA, REASON_SESSION_VANISHED,
    },
    Inner,
};
use crate::engine::{capture_rebind::CameraEdits, lifecycle::Launch, Engine, STANDBY_LEG_ID};
use cerastream_ipc::error::CaptureCause;
use cerastream_ipc::events::Event;

const SLICE: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) enum Outcome {
    Proven,
    Live,
}

impl State {
    fn open_window(&mut self, at: Instant, limit: Duration) -> Instant {
        *self.due.get_or_insert(at + limit)
    }
}

impl Session {
    fn camera_switch(&self) -> bool {
        self.switch.is_some() && self.rebind.is_some()
    }

    pub(in crate::engine) fn choose_survivor(
        &mut self,
        now: Instant,
        edits: &mut CameraEdits,
        expired: bool,
    ) -> Vec<Event> {
        let mut notices = Vec::new();
        if !self.camera_switch() {
            return notices;
        }
        let graph = self.picture.graph.clone();
        let (strict, stalled, settling) = {
            let s = graph.state.lock();
            (s.strict && s.provisional, s.stalled(now), s.settling)
        };
        if strict || (!expired && !settling) {
            return notices;
        }
        let black = self.active == STANDBY_LEG_ID;
        if settling && !stalled && !black && !expired {
            let mut s = graph.state.lock();
            if !s.provisional && s.crossing.is_some() {
                s.settling = false;
                graph.finish();
            }
            return notices;
        }
        let spare = self.warming_spare(now);
        if black {
            if let Some(id) = spare {
                if self.set_active_leg(&id, edits) {
                    self.leave_standby();
                }
            }
            return notices;
        }
        if !self
            .legs
            .iter()
            .any(|l| l.is_capture && l.id == self.active)
        {
            return notices;
        }
        let id = self.active.clone();
        let fresh = self.leg_pad(&id).is_some_and(|pad| graph.fresh(pad, now));
        if !expired && fresh && spare.is_none() {
            return notices;
        }
        if expired {
            let mut state = graph.state.lock();
            state.missed = true;
            state.settling = true;
        }
        if !fresh {
            if spare.is_none() {
                notices.push(self.plan_standby(&id, Some(CaptureCause::NoSignal), edits));
            } else {
                self.plan_degrade(&id, edits);
                if let Some(ctx) = &mut self.rebind {
                    ctx.capture_causes
                        .insert(id.clone(), CaptureCause::NoSignal);
                }
                notices.push(crate::engine::capture_resilience::capture_degraded_notice(
                    &id,
                    "no advancing video",
                    Some(CaptureCause::NoSignal),
                ));
            }
        } else if let Some(open) = self.leg_pad(&id).and_then(|pad| graph.token(pad)) {
            // A stopped crossing is not an unplug. Wait for a new pair before
            // this still-open producer can compete again.
            if let Some(input) = graph.state.lock().inputs.get_mut(&open) {
                input.progress = Progress::default();
            }
        }
        if let Some(next) = spare {
            self.set_active_leg(&next, edits);
        } else if self.active != STANDBY_LEG_ID && self.set_active_leg(STANDBY_LEG_ID, edits) {
            self.standby_since = Some(std::time::SystemTime::now());
            self.enter_standby_bitrate_floor();
        }
        notices
    }

    fn expire_silent(&mut self, now: Instant, edits: &mut CameraEdits) {
        let silent: Vec<_> = self
            .legs
            .iter()
            .filter(|leg| {
                leg.is_capture
                    && leg.id != self.active
                    && !self.picture.graph.fresh(&leg.sink_pad, now)
            })
            .map(|l| l.id.clone())
            .collect();
        for id in silent {
            self.plan_degrade(&id, edits);
            if let Some(ctx) = &mut self.rebind {
                ctx.capture_causes.insert(id, CaptureCause::NoSignal);
            }
        }
    }
}

impl Engine {
    /// The owner polls outside `inner`. The final check, ownership transfer
    /// and verdict are in a single `inner` section. Posting only needs `state`.
    pub(in crate::engine) async fn program_outcome<T>(
        &self,
        attempt: Option<&str>,
        deadlines: ChangeDeadlines,
        needs_camera: bool,
        decide: impl FnOnce(&mut Inner, Outcome) -> T,
    ) -> Result<T, String> {
        let path = if attempt.is_some() {
            CutIn::Apply
        } else {
            CutIn::Camera
        };
        let open = |inner: &Inner| {
            !inner.stop_cuts_in(path) && attempt.is_none_or(|a| inner.stop_ledger.change.is_open(a))
        };
        let end = Instant::now() + deadlines.gate();
        loop {
            let poll = {
                let inner = self.inner.lock();
                if !open(&inner) {
                    return Err("stopped".into());
                }
                inner.session.as_ref().and_then(Session::reserve_sources)
            };
            if let Some(read) = poll {
                read.poll();
            }
            let mut edits = CameraEdits::default();
            let (notices, deadline) = {
                let mut inner = self.inner.lock();
                if !open(&inner) {
                    return Err("stopped".into());
                }
                let session = inner.session.as_mut().ok_or(REASON_SESSION_VANISHED)?;
                let graph = session.picture.graph.clone();
                let now = Instant::now();
                let mut notices = session.consume_losses(&mut edits);
                let (deadline, stalled, strict, missed) = {
                    let mut s = graph.state.lock();
                    if !notices.is_empty() {
                        s.settling = true;
                    }
                    (s.due.unwrap_or(end), s.stalled(now), s.strict, s.missed)
                };
                if needs_camera
                    && session.camera_switch()
                    && session.active == STANDBY_LEG_ID
                    && !missed
                {
                    return Err(REASON_NO_CAMERA.into());
                }
                let expired = now >= deadline && stalled && !strict;
                notices.extend(session.choose_survivor(now, &mut edits, expired));
                (notices, deadline)
            };
            edits.run(Some(&self.kept_capture), Some((&self.inner, path)));
            for event in notices {
                self.publish(event);
            }
            {
                let mut inner = self.inner.lock();
                if !open(&inner) {
                    return Err("stopped".into());
                }
                let session = inner.session.as_ref().ok_or(REASON_SESSION_VANISHED)?;
                if let Some(error) = session
                    .pixel_audit
                    .as_ref()
                    .and_then(|a| a.violation().err())
                {
                    return Err(error.to_string());
                }
                let sample = session.gate_sample();
                let graph = session.picture.graph.clone();
                let mut state = graph.state.lock();
                if state.ended || state.retired {
                    return Err("program ended before confirmation".into());
                }
                let now = Instant::now();
                let outcome = if sample.satisfied() && session.picture.proved(&state) {
                    Some(Outcome::Proven)
                } else if now >= deadline || (state.missed && state.started() && sample.satisfied())
                {
                    let viable = session.picture.real()
                        && sample.playing
                        && !state.pending
                        && (state.crossing.is_some() && !state.stalled(now)
                            || session.camera_switch() && state.settling && !state.stalled(now)
                            || state.selected.is_none() && state.started());
                    if !viable {
                        return Err(REASON_GATE_TIMEOUT.into());
                    }
                    Some(Outcome::Live)
                } else {
                    None
                };
                if let Some(outcome) = outcome {
                    state.provisional = false;
                    state.settling = state.settling
                        && (state.crossing.is_none()
                            || (session.active == STANDBY_LEG_ID
                                && session.legs.iter().any(|l| l.is_capture)));
                    let need_route = attempt.is_none()
                        && session.camera_switch()
                        && self.known_good.lock().confirmed_target().is_none();
                    if !state.settling && !need_route {
                        graph.finish();
                    }
                    drop(state);
                    return Ok(decide(&mut inner, outcome));
                }
            }
            tokio::time::sleep_until((Instant::now() + SLICE).min(deadline).into()).await;
        }
    }

    pub(in crate::engine) async fn wait_for_program(
        &self,
        session: &mut Session,
        launch: Launch,
        due: Instant,
        cancel: &impl Fn() -> bool,
    ) -> Result<(), EngineError> {
        let window = self.change_deadlines.lock().gate();
        let graph = session.picture.graph.clone();
        let fresh = launch == Launch::Fresh;
        loop {
            if cancel() {
                return Err(EngineError::StartCancelled);
            }
            if let Some(read) = session.reserve_sources() {
                read.poll();
            }
            let mut edits = CameraEdits::default();
            let losses = session.consume_losses(&mut edits);
            let now = Instant::now();
            let (result, current, pending) = session.pipeline.state(gst::ClockTime::ZERO);
            let result = result.map_err(|e| {
                EngineError::Internal(format!("pipeline did not reach PLAYING: {e}"))
            })?;
            let playing = crate::engine::play_state::settled(result, current, pending);
            let deadline = {
                let mut s = graph.state.lock();
                if s.ended {
                    return Err(invalid("pipeline did not reach PLAYING or input ended"));
                }
                if !losses.is_empty() && !s.strict {
                    s.settling = true;
                }
                let crossed = s.crossing.is_some() || s.selected.is_none();
                if playing
                    && (!session.picture.real()
                        || (fresh && s.started())
                        || (!fresh && crossed && s.clear()))
                {
                    if !fresh && session.picture.real() {
                        s.open_window(now.min(due), window);
                    }
                    drop(s);
                    edits.run(None, None);
                    for notice in losses {
                        self.publish(notice);
                    }
                    return Ok(());
                }
                if now < due {
                    due
                } else if playing && crossed || !fresh && !s.strict && session.camera_switch() {
                    s.open_window(due, window)
                } else if !playing {
                    return Err(crate::engine::play_state::timeout_error(
                        gst::ClockTime::from_seconds(5),
                        result,
                        current,
                        pending,
                    ));
                } else {
                    return Err(invalid("no selected video at the PLAYING deadline"));
                }
            };
            let expired = now >= due && {
                let s = graph.state.lock();
                s.crossing.is_none() && !s.missed && !s.strict
            };
            let fallback = session.choose_survivor(now, &mut edits, expired);
            if expired {
                session.expire_silent(now, &mut edits);
            }
            edits.run(None, None);
            for notice in losses.into_iter().chain(fallback) {
                self.publish(notice);
            }
            if now >= deadline {
                return Err(invalid("pipeline did not reach PLAYING with program video"));
            }
            tokio::time::sleep_until((now + SLICE).min(deadline).into()).await;
        }
    }
}
