//! Change traces must distinguish a built graph from one that actually sent.
use super::*;
use crate::engine::{held_devices::Rebuild, Engine, STANDBY_LEG_ID};
use cerastream_core::jlog;
use cerastream_ipc::messages::StartParams;
use std::fmt;
use std::sync::atomic::AtomicUsize;

#[derive(Clone)]
pub(in crate::engine) struct Trace {
    attempt: String,
    graph: u64,
    role: &'static str,
    size: String,
    start: Instant,
    tracks: Vec<(String, Arc<AtomicUsize>)>,
}

fn token(value: &str) -> String {
    if value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        value.to_owned()
    } else {
        "redacted".into()
    }
}

pub(in crate::engine) fn reason(value: &str) -> &'static str {
    match value {
        "no_camera" => "no_camera",
        "no-picture-to-match" => "no_picture",
        "gate_timeout" => "gate_timeout",
        "stopped" => "stopped",
        "picture_unconfirmed_live" => "picture_unconfirmed_live",
        "teardown_timeout" => "teardown_timeout",
        "program ended before confirmation" => "ended",
        "" => "none",
        _ if value.contains("capture-source-unavailable") => "capture_unavailable",
        _ if value.contains("mic-route-proof-unavailable") => "mic_proof",
        _ if value.contains("audio-device-unavailable") => "audio_unavailable",
        _ if value.contains("with program video") => "program_timeout",
        _ if value.contains("PLAYING") => "playback",
        _ => "other",
    }
}

fn at(time: Instant) -> i128 {
    let now = Instant::now();
    i128::from(glib::monotonic_time()) + time.saturating_duration_since(now).as_micros() as i128
        - now.saturating_duration_since(time).as_micros() as i128
}

impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "mono_us={} attempt={} graph={} role={} size={} elapsed_ms={}",
            glib::monotonic_time(),
            self.attempt,
            self.graph,
            self.role,
            self.size,
            self.start.elapsed().as_millis()
        )
    }
}

impl Rebuild {
    pub(in crate::engine) fn begin_trace(&mut self, attempt: &str, params: &StartParams) {
        self.trace = Some(Trace {
            attempt: token(attempt),
            graph: 0,
            role: "candidate",
            size: token(params.resolution.as_deref().unwrap_or("auto")),
            start: Instant::now(),
            tracks: Vec::new(),
        });
    }

    pub(in crate::engine) fn stage(&self, stage: &str, result: &str, cause: &str, rollback: &str) {
        if let Some(t) = &self.trace {
            jlog!(Info, "change.stage {t} stage={stage} result={result} cause={} rollback_cause={} restoring={}",
                reason(cause), reason(rollback), self.restoring);
        }
    }
}

impl Engine {
    pub(in crate::engine) fn traced_build(
        &self,
        params: &StartParams,
        build: impl FnOnce() -> Result<Session, EngineError>,
    ) -> Result<Session, EngineError> {
        let trace = {
            let mut inner = self.inner.lock();
            let r = &mut inner.rebuild;
            if let Some(t) = &mut r.trace {
                t.graph += 1;
                t.role = if r.device_free {
                    "standby"
                } else if r.restoring {
                    "rollback"
                } else {
                    "candidate"
                };
                t.size = token(
                    params
                        .locked_size
                        .as_deref()
                        .or(params.resolution.as_deref())
                        .unwrap_or("auto"),
                );
            }
            r.stage("build", "enter", "", "");
            r.trace.clone()
        };
        let result = build();
        if let Some(mut t) = trace {
            match &result {
                Ok(session) => {
                    t.size = token(&session.encode_resolution);
                    if let Some(mux) = session.pipeline.by_name("mux") {
                        for pad in mux.sink_pads() {
                            let count = Arc::new(AtomicUsize::new(0));
                            let n = count.clone();
                            let graph = Arc::downgrade(&session.picture.graph);
                            let mask = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
                            if pad
                                .add_probe(mask, move |_, info| {
                                    if !graph
                                        .upgrade()
                                        .is_some_and(|g| g.observing.load(Ordering::Acquire))
                                    {
                                        return gst::PadProbeReturn::Remove;
                                    }
                                    n.fetch_add(
                                        info.buffer_list().map_or(1, |b| b.len()),
                                        Ordering::Relaxed,
                                    );
                                    gst::PadProbeReturn::Ok
                                })
                                .is_some()
                            {
                                t.tracks.push((token(pad.name().as_str()), count));
                            }
                        }
                    }
                    session.picture.graph.state.lock().trace = Some(t);
                    self.inner.lock().rebuild.stage("build", "ok", "", "");
                }
                Err(error) => {
                    self.inner
                        .lock()
                        .rebuild
                        .stage("build", "error", &error.to_string(), "");
                    jlog!(
                        Info,
                        "launch.stage {t} stage=build_error result={:?}",
                        error.rpc_code()
                    );
                }
            }
        }
        result
    }
}

impl State {
    pub(super) fn log_loss(&self, open: Option<Open>, source: &str, early: bool, before: bool) {
        if let Some(t) = &self.trace {
            jlog!(Info, "change.loss {t} open={open:?} source={source} provisional={} sends={} pre_send_eos={early} keep_before={before} keep_after={}",
                self.provisional, self.delivery.as_ref().map_or(0, |l| l.count()), self.keep_standby);
        }
    }

    pub(super) fn log_picture(&self, stage: &str) {
        if let Some(t) = &self.trace {
            jlog!(
                Info,
                "launch.stage {t} stage={stage} result=ok selected={:?} raw={} cut={} pictures={}",
                self.selected,
                self.raw,
                self.cut,
                self.pictures.count()
            );
        }
    }
}

impl Session {
    pub(in crate::engine) fn launch_stage(&self, stage: &str, result: &str, due: Option<Instant>) {
        let s = self.picture.graph.state.lock();
        if let Some(t) = &s.trace {
            let count = self.legs.iter().filter(|leg| leg.is_capture).count();
            let active = if self.active == STANDBY_LEG_ID {
                "standby"
            } else {
                "input"
            };
            jlog!(Info, "launch.stage {t} stage={stage} result={result} active={active} capture_count={count} strict={} selected={:?} due_us={}",
                s.strict, s.selected, due.map_or(0, at));
        }
    }

    pub(super) fn trace_wait(&self, result: &str, due: Instant, deadline: Instant) {
        let Some(t) = self.picture.graph.state.lock().trace.clone() else {
            return;
        };
        let (gst_result, current, pending) = self.pipeline.state(gst::ClockTime::ZERO);
        let age = self.egress.timeline.age_ms(&self.pipeline);
        let mut sound = Vec::new();
        if let Some(branch) = &self.audio {
            sound.push(branch.lock().actual_pad());
        }
        if let Some(mix) = &self.audio_mix {
            for (_, branch) in mix.device_branches() {
                sound.push(branch.lock().actual_pad());
            }
        }
        let counts: Vec<_> = t
            .tracks
            .iter()
            .map(|(name, n)| (name, n.load(Ordering::Relaxed)))
            .collect();
        let s = self.picture.graph.state.lock();
        jlog!(Info, "launch.wait {t} result={result} stream_age_ms={age:?} sound_pad={sound:?} mux_buffers={counts:?} due_us={} deadline_us={} gst_result={gst_result:?} current={current:?} pending_state={pending:?} selected={:?} crossing={} pending_selection={} readers={} losses={} ended={} retired={} missed={} raw={} cut={} pictures={}",
            at(due), at(deadline), s.selected, s.crossing.is_some(), s.pending, s.readers,
            s.lost().len() + s.changed.len(), s.ended, s.retired, s.missed, s.raw, s.cut, s.pictures.count());
    }

    pub(in crate::engine) fn trace_delivery(&self, stage: &str, result: &str) {
        let Some(t) = self.picture.graph.state.lock().trace.clone() else {
            return;
        };
        let backlog = self.egress.ring.stats().backlog_chunks;
        let s = self.picture.graph.state.lock();
        let black = self.active == STANDBY_LEG_ID;
        let warming = black && self.legs.iter().any(|leg| leg.is_capture);
        jlog!(Info, "change.delivery {t} stage={stage} worker_started={} sends={} produced={} backlog={backlog} reconnect_in_flight={} black={black} warming={warming} keep_standby={} proved={} result={result}",
            self.egress_thread.is_some(), self.liveness.count(), self.produced.load(Ordering::Relaxed),
            self.egress.reconnect_in_flight.load(Ordering::Acquire), s.keep_standby, self.picture.proved(&s));
    }
}
