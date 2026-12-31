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
                if s.layout_revision.is_none() {
                    graph.finish();
                }
            }
            return notices;
        }
        let spare = self.warming_spare(now);
        if black {
            if let Some(id) = spare {
                self.set_active_leg(&id, edits);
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
            notices.push(self.lose_signal(&id, spare, edits));
            return notices;
        }
        if let Some(open) = self.leg_pad(&id).and_then(|pad| graph.token(pad)) {
            // A stopped crossing is not an unplug. Wait for a new pair before
            // this still-open producer can compete again.
            if let Some(input) = graph.state.lock().inputs.get_mut(&open) {
                input.progress = Progress::default();
            }
        }
        self.set_active_leg(spare.as_deref().unwrap_or(STANDBY_LEG_ID), edits);
        notices
    }

    /// Drop the camera on air, which delivers nothing, and go on with `spare` or in black.
    pub(in crate::engine) fn lose_signal(
        &mut self,
        id: &str,
        spare: Option<String>,
        edits: &mut CameraEdits,
    ) -> Event {
        let cause = Some(CaptureCause::NoSignal);
        let Some(next) = spare else {
            return self.plan_standby(id, cause, edits);
        };
        self.plan_degrade(id, edits);
        if let Some(ctx) = &mut self.rebind {
            ctx.capture_causes
                .insert(id.to_string(), CaptureCause::NoSignal);
        }
        self.set_active_leg(&next, edits);
        crate::engine::capture_resilience::capture_degraded_notice(id, "no advancing video", cause)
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
        #[cfg(test)]
        {
            let barrier = self.program_delivery_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                entered.send(()).unwrap();
                resume.await.unwrap();
            }
        }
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
            let mut edits = CameraEdits::held_by(Some(&self.kept_capture));
            let (notices, deadline) = {
                let mut inner = self.inner.lock();
                if !open(&inner) {
                    return Err("stopped".into());
                }
                let session = inner.session.as_mut().ok_or(REASON_SESSION_VANISHED)?;
                let graph = session.picture.graph.clone();
                let now = Instant::now();
                let mut notices = session.consume_losses(&mut edits);
                let (deadline, stalled, strict) = {
                    let s = graph.state.lock();
                    (s.due.unwrap_or(end), s.stalled(now), s.strict)
                };
                let expired = now >= deadline && stalled && !strict;
                notices.extend(session.choose_survivor(now, &mut edits, expired));
                (notices, inner.rebuild.limit(deadline))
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
                // Black can bridge a positive loss while a real spare warms.
                // It proves neither that camera nor an empty roster. Inspect
                // the result of the cut, under the original proof deadline.
                let black = session.camera_switch() && session.active == STANDBY_LEG_ID;
                let warming = black && session.legs.iter().any(|leg| leg.is_capture);
                // Starting empty still refuses the trial. A live cut to black
                // can prove the producer, never the requested camera settings.
                let standby = needs_camera && black && !warming;
                if standby && !state.missed && !state.keep_standby {
                    return Err(REASON_NO_CAMERA.into());
                }
                let now = Instant::now();
                let outcome = if !warming && sample.satisfied() && session.picture.proved(&state) {
                    Some(if standby {
                        Outcome::Live
                    } else {
                        Outcome::Proven
                    })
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
                    state.admitted = true;
                    state.settling = state.settling && (state.crossing.is_none() || warming);
                    let need_route = attempt.is_none()
                        && session.camera_switch()
                        && self.known_good.lock().confirmed_target().is_none();
                    let finish = !state.settling && !need_route;
                    let switching = session.camera_switch();
                    drop(state);
                    let result = decide(&mut inner, outcome);
                    // Keep stamping and counting through every cut while the pair is owed.
                    if switching && outcome == Outcome::Proven && inner.covering_layout() {
                        let mut state = graph.state.lock();
                        state.layout_revision = Some(state.revision);
                    } else if finish {
                        graph.finish();
                    }
                    return Ok(result);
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
        session.trace_wait("enter", due, due);
        let mut deadline = due;
        let result = self
            .wait_program_loop(session, launch, due, cancel, &mut deadline)
            .await;
        let code = match &result {
            Ok(()) => "admitted",
            Err(EngineError::StartCancelled) => "cancelled",
            Err(EngineError::Internal(detail))
                if detail.ends_with("standby did not cross the selector") =>
            {
                "standby_no_crossing"
            }
            Err(EngineError::Internal(detail)) if detail.ends_with("with program video") => {
                "program_timeout"
            }
            Err(EngineError::Internal(detail)) if detail.ends_with("or input ended") => "ended",
            Err(EngineError::Internal(detail)) if detail.ends_with("PLAYING deadline") => {
                "no_selection"
            }
            Err(_) => "playback_error",
        };
        session.trace_wait(code, due, deadline);
        result
    }

    async fn wait_program_loop(
        &self,
        session: &mut Session,
        launch: Launch,
        due: Instant,
        cancel: &impl Fn() -> bool,
        reported: &mut Instant,
    ) -> Result<(), EngineError> {
        let window = self.change_deadlines.lock().gate();
        let graph = session.picture.graph.clone();
        let fresh = launch == Launch::Fresh;
        let standby = launch == Launch::Apply
            && {
                let inner = self.inner.lock();
                inner.rebuild.restoring && !inner.rebuild.device_free
            }
            && session.camera_switch()
            && session.picture.real();
        let mut empty_since = None;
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
                let crossed = s.crossing.is_some() || s.selected.is_none();
                if playing
                    && (!session.picture.real()
                        || (fresh && s.started())
                        || (!fresh && crossed && s.clear()))
                {
                    if !fresh && session.picture.real() {
                        *reported = s.open_window(now.min(due), window);
                    }
                    drop(s);
                    edits.run(None, None);
                    for notice in losses {
                        self.publish(notice);
                    }
                    return Ok(());
                }
                // Only a selected black leg with no remaining camera has
                // nothing to warm. A failed cut must leave time for rescue.
                if standby
                    && session.active == STANDBY_LEG_ID
                    && !s.missed
                    && !session.legs.iter().any(|leg| leg.is_capture)
                    && s.crossing.is_none()
                    && s.clear()
                {
                    if empty_since.get_or_insert(now).elapsed() >= Duration::from_secs(1) {
                        return Err(invalid("standby did not cross the selector"));
                    }
                } else {
                    empty_since = None;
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
            if deadline != *reported {
                *reported = deadline;
                session.trace_wait("extended", due, deadline);
            }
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
