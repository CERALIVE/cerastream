//! The `reload-config` handler — the idle-safe partial-update surface.
//!
//! Extracted from the engine facade so the surface can carry settings that are
//! not bitrate/SRT/audio without pushing the facade past its pure-LOC ceiling.
//! No behaviour changed in the move.
//!
//! Every field here must be safe to set while a stream is LIVE *or* idle. That
//! is the line between this and `change-config`, which transactionally replaces
//! a running session: `reload-config` either applies immediately (bitrate, audio
//! delay) or records a persistent fact the next session build reads
//! ([`ReloadConfigParams::preview_encode`]).

use std::future::Future;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::FailoverRatePolicy;
use cerastream_ipc::messages::{
    clamp_audio_delay_ms_signed, BitrateControl, ReloadApplies, ReloadAudioConfig, ReloadBitrate,
    ReloadConfigParams, ReloadConfigResult, ReloadLive,
};
use cerastream_ipc::start_attempt::StartAttemptId;
use tokio::time::{timeout_at, Instant};

use super::bitrate_bounds::{resolve_reload_bounds, BitrateBounds};
use super::encode::{
    clamp_audio_delay_ms, encoder_bitrate_kbps, floor_bitrate_kbps, set_audio_delay_signed,
    set_encoder_bitrate,
};
use super::preview_encode::config_mode_from_wire;
use super::{Engine, Inner, STANDBY_LEG_ID};

impl Engine {
    pub(crate) async fn reload_config_impl(
        &self,
        params: ReloadConfigParams,
    ) -> Result<ReloadConfigResult, EngineError> {
        self.reload_config_with_commit_hooks(params, || {}, std::future::ready(()))
            .await
    }

    pub(super) async fn reload_config_with_commit_hooks(
        &self,
        params: ReloadConfigParams,
        before_bitrate_commit: impl FnOnce(),
        before_backend_commit: impl Future<Output = ()> + Send + 'static,
    ) -> Result<ReloadConfigResult, EngineError> {
        if let Some(stream) = params.live_target() {
            #[cfg(test)]
            self.live_reload_pause().await;
            let result = self.reload_live(stream, &params, before_bitrate_commit)?;
            // After the `inner` section: the meter tick takes the meter before `inner`.
            if result.live == Some(ReloadLive::Applied) {
                if let Some(meter_device) = params
                    .audio
                    .as_ref()
                    .and_then(|audio| audio.meter_device.clone())
                {
                    self.set_meter_preference(meter_device).await?;
                }
            }
            #[cfg(test)]
            self.live_reload_report(result.live);
            return Ok(result);
        }
        let mut applied = params.clone();
        // A bitrate-bearing reload is a NO-OP during passthrough (no encoder to
        // drive) — report it honestly rather than let the loop think it adapted.
        let mut bitrate_control = None;
        let mut reason = None;
        let mut applies = None;
        if let Some(bitrate) = &params.bitrate {
            let mut inner = self.inner.lock();
            let plan = plan_bitrate(&inner, bitrate)?;
            before_bitrate_commit();
            (bitrate_control, reason) = commit_bitrate(&mut inner, bitrate, plan)?;
        }
        if let Some(audio) = applied.audio.as_mut() {
            if let Some(backend) = audio.backend {
                let backend = super::audio_backend::backend_from_wire(backend);
                if !self.save_next_audio_backend(backend) {
                    let budget = self.change_deadlines.lock().teardown();
                    let end = Instant::now() + budget;
                    // A clean rebuild gap is not idle ownership. Hold lifecycle
                    // only long enough to classify and install the retained job.
                    let lifecycle = timeout_at(end, self.lifecycle.lock()).await.map_err(|_| {
                        EngineError::Internal(
                            "idle audio backend reload admission timed out".into(),
                        )
                    })?;
                    if !self.save_next_audio_backend(backend) {
                        let mut receipt = self.lifecycle_jobs.while_open(|| {
                            Ok(self.install_idle_audio_reload(backend, before_backend_commit))
                        })?;
                        drop(lifecycle);
                        timeout_at(end, async {
                            let mut reap = tokio::time::interval(std::time::Duration::from_millis(2));
                            loop {
                                tokio::select! {
                                    result = &mut receipt => return result.map_err(|_| {
                                        EngineError::Internal("idle audio backend settlement lost".into())
                                    })?,
                                    _ = reap.tick() => self.session_retirement_tick(),
                                }
                            }
                        })
                        .await
                        .map_err(|_| EngineError::Internal(
                            "idle audio backend apply timed out; settlement is pending".into(),
                        ))??;
                    }
                }
                applies = Some(ReloadApplies::NextSession);
            }
            if let Some(delay_ms) = audio.delay_ms.as_mut() {
                let clamped = clamp_audio_delay_ms(*delay_ms);
                commit_delay(&mut self.inner.lock(), signed_delay(clamped)?)?;
                *delay_ms = clamped;
            }
        }
        // The authoritative preview-encoder fact, WRITTEN — not echoed. A live
        // session keeps the encoder it was built with (the graph fixes it); the
        // next session build reads this.
        if let Some(mode) = params.preview_encode {
            self.cfg.lock().preview.preview_encode = config_mode_from_wire(mode);
        }
        if let Some(policy) = params.failover_rate_policy {
            commit_policy(&mut self.inner.lock(), policy);
        }
        // Idle-safe by design: the meter's selection policy sits above the lease,
        // so an operator changing the audio source while not streaming is exactly
        // when this must take effect (`switch-audio` is stream-only). Last, so a reload
        // dropped while it waits for the meter has written everything else.
        if let Some(meter_device) = params
            .audio
            .as_ref()
            .and_then(|audio| audio.meter_device.clone())
        {
            self.set_meter_preference(meter_device).await?;
        }
        let result = ReloadConfigResult {
            live: None,
            applied,
            bitrate_control,
            reason,
            applies,
        };
        #[cfg(test)]
        self.live_reload_report(result.live);
        Ok(result)
    }

    /// A `live_only` reload: all or nothing against the named stream, in one
    /// `inner` section with no await. It never installs an idle reload, so it never
    /// waits for the lifecycle lock. `at_audio_boundary` runs inside the section,
    /// between the bitrate and audio writes. The caller sets an applied reload's
    /// meter preference after it.
    fn reload_live(
        &self,
        stream: &StartAttemptId,
        params: &ReloadConfigParams,
        at_audio_boundary: impl FnOnce(),
    ) -> Result<ReloadConfigResult, EngineError> {
        let backend = params.audio.as_ref().and_then(|audio| audio.backend);
        let mut inner = self.inner.lock();
        if !inner.is_current_stream(stream) {
            return Ok(live_result(
                ReloadLive::NotLive,
                ReloadConfigParams::default(),
            ));
        }
        if inner.session.is_none() {
            // The stream still owns its Start, rebuild or retained slot: save only
            // the backend preference its restore or next Start reads.
            let Some(backend) = backend else {
                return Ok(live_result(
                    ReloadLive::NotLive,
                    ReloadConfigParams::default(),
                ));
            };
            self.cfg.lock().audio.backend = super::audio_backend::backend_from_wire(backend);
            let mut result = live_result(
                ReloadLive::NextOnly,
                ReloadConfigParams {
                    audio: Some(ReloadAudioConfig {
                        backend: Some(backend),
                        ..ReloadAudioConfig::default()
                    }),
                    ..ReloadConfigParams::default()
                },
            );
            result.applies = Some(ReloadApplies::NextSession);
            return Ok(result);
        }
        // Validate every field before the first write.
        let plan = params
            .bitrate
            .as_ref()
            .map(|bitrate| plan_bitrate(&inner, bitrate))
            .transpose()?;
        let delay = params.audio.as_ref().map(live_delay).transpose()?.flatten();
        // `srt` and the balancer are not live-reloadable: `applied` leaves them out
        // rather than claim them.
        let mut applied = ReloadConfigParams {
            live_only: None,
            stream_id: None,
            srt: None,
            ..params.clone()
        };
        if let Some(bitrate) = applied.bitrate.as_mut() {
            bitrate.balancer = None;
        }
        let (bitrate_control, reason) = match (params.bitrate.as_ref(), plan) {
            (Some(bitrate), Some(plan)) => commit_bitrate(&mut inner, bitrate, plan)?,
            _ => (None, None),
        };
        // A passthrough graph applies no bounds; `reason` says why.
        if bitrate_control == Some(BitrateControl::SourceFixed) {
            applied.bitrate = None;
        }
        at_audio_boundary();
        if let Some(delay) = delay {
            commit_delay(&mut inner, delay)?;
            if let Some(audio) = applied.audio.as_mut() {
                if audio.delay_ms_signed.is_some() {
                    audio.delay_ms_signed = Some(delay);
                    audio.delay_ms = None;
                } else {
                    audio.delay_ms = u32::try_from(delay).ok();
                }
            }
        }
        if let Some(backend) = backend {
            self.cfg.lock().audio.backend = super::audio_backend::backend_from_wire(backend);
        }
        if let Some(mode) = params.preview_encode {
            self.cfg.lock().preview.preview_encode = config_mode_from_wire(mode);
        }
        if let Some(policy) = params.failover_rate_policy {
            commit_policy(&mut inner, policy);
        }
        drop(inner);
        Ok(ReloadConfigResult {
            live: Some(ReloadLive::Applied),
            applied,
            bitrate_control,
            reason,
            applies: backend.map(|_| ReloadApplies::NextSession),
        })
    }
}

fn live_result(live: ReloadLive, applied: ReloadConfigParams) -> ReloadConfigResult {
    ReloadConfigResult {
        live: Some(live),
        applied,
        bitrate_control: None,
        reason: None,
        applies: None,
    }
}

/// A bitrate reload, resolved against the session's current pair before any write.
struct BitratePlan {
    standby: bool,
    proposed: Option<BitrateBounds>,
}

fn plan_bitrate(inner: &Inner, bitrate: &ReloadBitrate) -> Result<BitratePlan, EngineError> {
    // While on standby the live pair stays clamped to the floor
    // (`Session::enter_standby_bitrate_floor`); a reload updates ONLY the SAVED
    // pair, so it takes effect the moment standby exits. Otherwise resolve the
    // COMPLETE pair the session would end up with, and reject it, BEFORE anything
    // is mutated: `min` and `max` arrive independently, so one valid number can
    // still produce an inverted range against the half already in force.
    let standby = inner
        .session
        .as_ref()
        .is_some_and(|s| s.active == STANDBY_LEG_ID);
    let current = if standby {
        inner.session.as_ref().and_then(|s| s.standby_saved_bounds)
    } else {
        inner.session.as_ref().map(|s| s.bounds.get())
    };
    Ok(BitratePlan {
        standby,
        proposed: resolve_reload_bounds(current, bitrate.min_bitrate, bitrate.max_bitrate)?,
    })
}

/// Apply a planned bitrate reload; a passthrough graph reports it source-fixed.
fn commit_bitrate(
    inner: &mut Inner,
    bitrate: &ReloadBitrate,
    plan: BitratePlan,
) -> Result<(Option<BitrateControl>, Option<String>), EngineError> {
    let source_fixed = || {
        (
            Some(BitrateControl::SourceFixed),
            Some("passthrough".to_string()),
        )
    };
    let Some(session) = inner.session.as_mut() else {
        return Ok((None, None));
    };
    if plan.standby {
        if session.encoder.is_none() {
            return Ok(source_fixed());
        }
        if let Some(bounds) = plan.proposed {
            session.standby_saved_bounds = Some(bounds);
        }
        return Ok((Some(BitrateControl::Encoder), None));
    }
    let Some(encoder) = session.encoder.clone() else {
        return Ok(source_fixed());
    };
    if let Some(bounds) = plan.proposed {
        // An explicit ceiling is applied as the new target, as it always was; a
        // min-only update must not jump the encode to the ceiling, so it re-floors
        // whatever the loop last wrote.
        let target = match bitrate.max_bitrate {
            Some(max) => max,
            None => encoder_bitrate_kbps(&encoder, session.bitrate_property, session.bitrate_unit)
                .min(bounds.max_kbps),
        };
        set_encoder_bitrate(
            &encoder,
            session.bitrate_property,
            session.bitrate_unit,
            floor_bitrate_kbps(target, bounds.min_kbps),
        )?;
        session.bounds.set(bounds);
    }
    Ok((Some(BitrateControl::Encoder), None))
}

/// The live delay a reload asks for: the signed value wins over the legacy
/// unsigned one, each clamped as at Start.
fn live_delay(audio: &ReloadAudioConfig) -> Result<Option<i32>, EngineError> {
    match (audio.delay_ms_signed, audio.delay_ms) {
        (Some(signed), _) => Ok(Some(clamp_audio_delay_ms_signed(signed))),
        (None, Some(unsigned)) => signed_delay(clamp_audio_delay_ms(unsigned)).map(Some),
        (None, None) => Ok(None),
    }
}

fn signed_delay(clamped: u32) -> Result<i32, EngineError> {
    i32::try_from(clamped)
        .map_err(|error| EngineError::Internal(format!("clamped audio delay: {error}")))
}

/// Apply a clamped A/V delay to the live session and remember it for rebuilds.
fn commit_delay(inner: &mut Inner, signed: i32) -> Result<(), EngineError> {
    let Some(session) = inner.session.as_ref() else {
        return Ok(());
    };
    let mut current_delay = session.audio_delay_ms.lock();
    set_audio_delay_signed(&session.pipeline, signed)?;
    *current_delay = signed;
    drop(current_delay);
    let Inner {
        current_params,
        intent,
        ..
    } = inner;
    for saved in [current_params.as_mut(), intent.intended.as_mut()]
        .into_iter()
        .flatten()
    {
        saved.audio.get_or_insert_with(Default::default).delay_ms = Some(signed);
    }
    Ok(())
}

fn commit_policy(inner: &mut Inner, policy: FailoverRatePolicy) {
    if policy == FailoverRatePolicy::Retime {
        inner.withdraw_rate_adaptation();
    }
    inner.failover_rate_policy = policy;
    if let Some(session) = inner.session.as_mut() {
        session.failover_rate_policy = policy;
    }
    if let Some(current) = inner.current_params.as_mut() {
        current.failover_rate_policy = Some(policy);
    }
    if let Some(intended) = inner.intent.intended.as_mut() {
        intended.failover_rate_policy = Some(policy);
    }
    inner.rate_adapt_dwell = None;
}

/// Test seam: entered, resume, and the reply's `live` once the section ran.
#[cfg(test)]
pub(super) type LiveReloadBarrier = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<Option<cerastream_ipc::messages::ReloadLive>>,
);

#[cfg(test)]
impl Engine {
    async fn live_reload_pause(&self) {
        let barrier = self.live_reload_barrier.lock().take();
        if let Some((entered, resume, done)) = barrier {
            *self.live_reload_done.lock() = Some(done);
            entered.send(()).expect("live reload observer");
            resume.await.expect("resume live reload");
        }
    }

    fn live_reload_report(&self, live: Option<cerastream_ipc::messages::ReloadLive>) {
        let done = self.live_reload_done.lock().take();
        if let Some(done) = done {
            let _caller = done.send(live);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    use cerastream_core::config::Config;
    use cerastream_hal::HardwareKind;
    use cerastream_ipc::messages::ReloadBitrate;
    use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

    use super::super::bitrate_bounds::BitrateBounds;
    use super::super::Session;
    use super::*;

    struct NoopTransport;
    impl Transport for NoopTransport {
        fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
            Ok(())
        }
        fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
            Ok(payload.len())
        }
        fn stats(&self) -> Result<TransportStats, TransportError> {
            Ok(TransportStats::default())
        }
        fn stop(&self) {}
    }

    fn engine_with_fake_session() -> Engine {
        let _ = gstreamer::init();
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let transport: Arc<dyn Transport> = Arc::new(NoopTransport);
        engine.inner.lock().session = Some(Session::fake(transport));
        engine
    }

    fn live_bounds(engine: &Engine) -> BitrateBounds {
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .map(|s| s.bounds.get())
            .expect("a fake session is installed")
    }

    fn reload_bitrate(min: Option<u32>, max: Option<u32>) -> ReloadConfigParams {
        ReloadConfigParams {
            bitrate: Some(ReloadBitrate {
                min_bitrate: min,
                max_bitrate: max,
                balancer: None,
            }),
            ..ReloadConfigParams::default()
        }
    }

    #[tokio::test]
    async fn inverted_partial_bitrate_bounds_are_rejected_before_session_mutation() {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);

        assert!(matches!(
            engine
                .reload_config_impl(reload_bitrate(Some(6_000), Some(500)))
                .await,
            Err(EngineError::ParamsInvalid(_))
        ));
    }

    /// The rejection must leave the live pair exactly as it was — a reload that
    /// mutated `min` and only then discovered `max` was smaller would install the
    /// inverted range it just refused.
    #[tokio::test]
    async fn a_rejected_reload_leaves_the_live_bounds_untouched() {
        let engine = engine_with_fake_session();
        let before = live_bounds(&engine);

        assert!(matches!(
            engine
                .reload_config_impl(reload_bitrate(Some(before.max_kbps + 1), None))
                .await,
            Err(EngineError::ParamsInvalid(_))
        ));

        assert_eq!(live_bounds(&engine), before);
    }

    /// A min-only reload used to update `Session::min_kbps` and nothing else, so
    /// the running balancer kept its spawn-time floor forever. The pair the loop
    /// reads is the assertion, because the loop is the consumer that was wrong.
    #[tokio::test]
    async fn a_min_only_reload_reaches_the_live_pair_the_balancer_reads() {
        let engine = engine_with_fake_session();
        let max = live_bounds(&engine).max_kbps;

        engine
            .reload_config_impl(reload_bitrate(Some(2_500), None))
            .await
            .expect("a min-only update inside the live ceiling is accepted");

        assert_eq!(live_bounds(&engine), BitrateBounds::new(2_500, max));
    }

    #[tokio::test]
    async fn a_max_only_reload_keeps_the_live_floor() {
        let engine = engine_with_fake_session();
        let min = live_bounds(&engine).min_kbps;

        engine
            .reload_config_impl(reload_bitrate(None, Some(9_000)))
            .await
            .expect("a max-only update above the live floor is accepted");

        assert_eq!(live_bounds(&engine), BitrateBounds::new(min, 9_000));
    }

    #[tokio::test]
    async fn an_atomic_pair_reload_installs_both_halves_at_once() {
        let engine = engine_with_fake_session();

        engine
            .reload_config_impl(reload_bitrate(Some(3_000), Some(12_000)))
            .await
            .expect("a complete valid pair is accepted");

        assert_eq!(live_bounds(&engine), BitrateBounds::new(3_000, 12_000));
    }

    /// Pause one reload after resolution: the non-vacuity check proves it still
    /// owns `inner` there, while a concurrent partial reload proves the final pair
    /// composes instead of restoring an omitted half from a stale snapshot.
    #[test]
    fn concurrent_partial_reloads_compose_without_losing_an_omitted_bound() {
        let engine = Arc::new(engine_with_fake_session());
        let expected = BitrateBounds::new(2_500, 9_000);
        let (paused_tx, paused_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);

        let min_engine = Arc::clone(&engine);
        let min_task = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(min_engine.reload_config_with_commit_hooks(
                    reload_bitrate(Some(2_500), None),
                    move || {
                        paused_tx.send(()).expect("signal the paused reload");
                        release_rx.recv().expect("release the paused reload");
                    },
                    std::future::ready(()),
                ))
        });
        paused_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the min-only reload reaches its commit boundary");

        let guard_held_at_commit = engine.inner.try_lock().is_none();
        let (max_started_tx, max_started_rx) = mpsc::sync_channel(0);
        let max_engine = Arc::clone(&engine);
        let max_task = std::thread::spawn(move || {
            max_started_tx
                .send(())
                .expect("signal the concurrent reload");
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(max_engine.reload_config_impl(reload_bitrate(None, Some(9_000))))
        });
        max_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the max-only reload starts while the min-only reload is paused");

        release_tx.send(()).expect("resume the min-only reload");
        min_task
            .join()
            .expect("the min reload task does not panic")
            .expect("the min-only reload is valid");
        max_task
            .join()
            .expect("the max reload task does not panic")
            .expect("the max-only reload is valid");

        assert!(
            guard_held_at_commit,
            "bounds resolution and commit must share one inner guard"
        );
        assert_eq!(live_bounds(&engine), expected);
    }
}
