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
use cerastream_ipc::messages::{
    BitrateControl, ReloadApplies, ReloadConfigParams, ReloadConfigResult,
};
use tokio::time::{timeout_at, Instant};

use super::bitrate_bounds::resolve_reload_bounds;
use super::encode::{
    clamp_audio_delay_ms, encoder_bitrate_kbps, floor_bitrate_kbps, set_audio_delay,
    set_encoder_bitrate,
};
use super::preview_encode::config_mode_from_wire;
use super::{Engine, STANDBY_LEG_ID};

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
        let mut applied = params.clone();
        // A bitrate-bearing reload is a NO-OP during passthrough (no encoder to
        // drive) — report it honestly rather than let the loop think it adapted.
        let mut bitrate_control = None;
        let mut reason = None;
        let mut applies = None;
        if let Some(bitrate) = &params.bitrate {
            let mut inner = self.inner.lock();
            let in_standby = inner
                .session
                .as_ref()
                .is_some_and(|s| s.active == STANDBY_LEG_ID);
            if in_standby {
                // While on standby the live pair stays clamped to the floor
                // (`Session::enter_standby_bitrate_floor`); a reload here updates
                // ONLY the SAVED pair, so it is remembered and takes effect the
                // moment standby exits, never un-clamping the live floor mid-standby.
                let current = inner.session.as_ref().and_then(|s| s.standby_saved_bounds);
                let proposed =
                    resolve_reload_bounds(current, bitrate.min_bitrate, bitrate.max_bitrate)?;
                before_bitrate_commit();
                if let Some(session) = inner.session.as_mut() {
                    if session.encoder.is_some() {
                        if let Some(bounds) = proposed {
                            session.standby_saved_bounds = Some(bounds);
                        }
                        bitrate_control = Some(BitrateControl::Encoder);
                    } else {
                        bitrate_control = Some(BitrateControl::SourceFixed);
                        reason = Some("passthrough".to_string());
                    }
                }
            } else {
                // Resolve the COMPLETE pair the session would end up with, and reject
                // it, BEFORE anything is mutated. `min` and `max` arrive independently,
                // so a request carrying one valid number can still produce an inverted
                // range against the half already in force — and mutating the two fields
                // one at a time is what let that range become live.
                let current = inner.session.as_ref().map(|s| s.bounds.get());
                let proposed =
                    resolve_reload_bounds(current, bitrate.min_bitrate, bitrate.max_bitrate)?;
                before_bitrate_commit();
                if let Some(session) = inner.session.as_mut() {
                    if let Some(encoder) = session.encoder.clone() {
                        if let Some(bounds) = proposed {
                            // An explicit ceiling is applied as the new target, as it
                            // always was; a min-only update must not jump the encode to
                            // the ceiling, so it re-floors whatever the loop last wrote.
                            let target = match bitrate.max_bitrate {
                                Some(max) => max,
                                None => encoder_bitrate_kbps(
                                    &encoder,
                                    session.bitrate_property,
                                    session.bitrate_unit,
                                )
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
                        bitrate_control = Some(BitrateControl::Encoder);
                    } else {
                        bitrate_control = Some(BitrateControl::SourceFixed);
                        reason = Some("passthrough".to_string());
                    }
                }
            }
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
            // Idle-safe by design: the meter's selection policy sits above the lease,
            // so an operator changing the audio source while not streaming is exactly
            // when this must take effect (`switch-audio` is stream-only).
            if let Some(meter_device) = audio.meter_device.clone() {
                self.audio_meter.lock().set_preferred_device(meter_device);
            }
            if let Some(delay_ms) = audio.delay_ms.as_mut() {
                let clamped = clamp_audio_delay_ms(*delay_ms);
                let mut inner = self.inner.lock();
                if let Some(session) = inner.session.as_ref() {
                    let mut current_delay = session.audio_delay_ms.lock();
                    set_audio_delay(&session.pipeline, clamped)?;
                    let signed = i32::try_from(clamped).map_err(|error| {
                        EngineError::Internal(format!("clamped audio delay: {error}"))
                    })?;
                    *current_delay = signed;
                    drop(current_delay);
                    let super::Inner {
                        current_params,
                        intent,
                        ..
                    } = &mut *inner;
                    for saved in [current_params.as_mut(), intent.intended.as_mut()]
                        .into_iter()
                        .flatten()
                    {
                        saved.audio.get_or_insert_with(Default::default).delay_ms = Some(signed);
                    }
                }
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
            let mut inner = self.inner.lock();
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
        Ok(ReloadConfigResult {
            applied,
            bitrate_control,
            reason,
            applies,
        })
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
