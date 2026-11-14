//! The simulated supervisor for `run` **without** `--config` (systemd
//! `Type=notify`, ADR-0005). The real engine + control-plane path is
//! [`crate::run`]; this loop drives the *same* sd_notify + watchdog gating against
//! a simulated frame producer so the supervision contract — and the
//! stall-injection seam (boot-parity CHECK 3) — is exercisable end-to-end under
//! `systemd-run` and the `notify_integration` test without the engine.
//!
//! Lifecycle: send `READY=1` once the control plane is up and the daemon is
//! healthy — an idle daemon is ready; readiness does NOT wait for a live stream
//! (see [`crate::watchdog::ready`]). Then pet `WATCHDOG=1` on a fixed cadence
//! **gated on frame liveness** (withheld on a zombie-encode stall) and send
//! `STOPPING=1` then exit 0 on `SIGTERM`. systemd is the sole restart authority: a
//! withheld ping lets the `WatchdogSec` deadline lapse so systemd kills and
//! respawns the process.

use std::env;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cerastream_core::liveness::FrameLiveness;

use crate::notify::{self, Notifier, State};
use crate::watchdog::{self, StallHook, Tick};

/// Read a `u64` env knob, falling back to `default` when unset or unparseable.
fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Tuning for the supervised loop. The `CERASTREAM_*` knobs are debug/test-only;
/// production runs on the defaults.
struct RunConfig {
    stall_threshold_ms: u64,
    ping_default_ms: u64,
    ready_delay_ms: u64,
    frame_interval_ms: u64,
    loop_tick_ms: u64,
    stall_after_ms: Option<u64>,
    stall_at_start: bool,
}

impl RunConfig {
    fn from_env() -> Self {
        Self {
            stall_threshold_ms: env_u64(
                "CERASTREAM_STALL_MS",
                cerastream_core::liveness::DEFAULT_STALL_MS,
            ),
            ping_default_ms: env_u64(
                "CERASTREAM_WATCHDOG_PING_MS",
                watchdog::DEFAULT_PING_INTERVAL_MS,
            ),
            ready_delay_ms: env_u64("CERASTREAM_READY_DELAY_MS", 0),
            frame_interval_ms: env_u64("CERASTREAM_FRAME_INTERVAL_MS", 33),
            loop_tick_ms: env_u64("CERASTREAM_RUN_TICK_MS", 200),
            stall_after_ms: env::var("CERASTREAM_DEBUG_STALL_AFTER_MS")
                .ok()
                .and_then(|v| v.parse().ok()),
            stall_at_start: env::var("CERASTREAM_DEBUG_STALL").as_deref() == Ok("1"),
        }
    }
}

/// Run the supervised loop until `SIGTERM`. Generic over [`Notifier`] so the
/// integration test can drive the real binary against a fake `$NOTIFY_SOCKET`.
pub fn run<N: Notifier>(notifier: &N) -> ExitCode {
    let cfg = RunConfig::from_env();
    let origin = Instant::now();
    let now_ms = move || origin.elapsed().as_millis() as u64;

    let term = Arc::new(AtomicBool::new(false));
    let stall = StallHook::new(cfg.stall_at_start);
    install_signals(&term, &stall);

    let liveness = Arc::new(FrameLiveness::new(cfg.stall_threshold_ms, now_ms()));
    let producer = spawn_frame_producer(
        Arc::clone(&liveness),
        stall.clone(),
        Arc::clone(&term),
        cfg.frame_interval_ms,
        origin,
    );

    // The control plane is up and the daemon is healthy (both simulated here);
    // signal READY=1. An idle daemon is ready — readiness does not wait for a live
    // stream (ADR-0005). The optional delay stands in for control-plane bring-up.
    if cfg.ready_delay_ms > 0 {
        sleep_interruptible(cfg.ready_delay_ms, &term);
    }
    let ready = watchdog::ready(true, true);
    if ready && !term.load(Ordering::Relaxed) {
        let _ = notifier.notify(State::Ready);
        cerastream_core::jlog!(Info, "READY=1 (control plane up, daemon healthy)");
    }

    let watchdog_usec = notify::watchdog_usec();
    let ping_interval = Duration::from_millis(watchdog::ping_interval_ms(
        cfg.ping_default_ms,
        watchdog_usec,
    ));
    cerastream_core::jlog!(
        Info,
        "watchdog: ping every {} ms (WatchdogSec usec = {:?})",
        ping_interval.as_millis(),
        watchdog_usec
    );

    let mut last_ping: Option<Instant> = None;
    while !term.load(Ordering::Relaxed) {
        if let Some(after) = cfg.stall_after_ms {
            if now_ms() >= after && !stall.is_engaged() {
                stall.engage();
                cerastream_core::jlog!(
                    Info,
                    "debug: stall injected after {after} ms (frame production halted)"
                );
            }
        }

        let due = last_ping.is_none_or(|t| t.elapsed() >= ping_interval);
        if due {
            match watchdog::tick(&liveness, &stall, now_ms()) {
                Tick::Ping => {
                    let _ = notifier.notify(State::Watchdog);
                    cerastream_core::jlog!(
                        Info,
                        "WATCHDOG=1 (frames advancing, count={})",
                        liveness.count()
                    );
                }
                Tick::Withhold(reason) => {
                    cerastream_core::jlog!(
                        Info,
                        "WATCHDOG withheld: {} (count={})",
                        reason.as_str(),
                        liveness.count()
                    );
                }
            }
            last_ping = Some(Instant::now());
        }

        thread::sleep(Duration::from_millis(cfg.loop_tick_ms));
    }

    let _ = notifier.notify(State::Stopping);
    cerastream_core::jlog!(Info, "STOPPING=1 (SIGTERM received, shutting down)");
    let _ = producer.join();
    ExitCode::SUCCESS
}

/// Install the supervision signal handlers: `SIGTERM`/`SIGINT` request shutdown;
/// `SIGUSR1` engages the stall hook (the runtime stand-in for the IPC debug
/// command that boot-parity CHECK 3 trips to force a watchdog restart).
fn install_signals(term: &Arc<AtomicBool>, stall: &StallHook) {
    use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1};
    let _ = signal_hook::flag::register(SIGTERM, Arc::clone(term));
    let _ = signal_hook::flag::register(SIGINT, Arc::clone(term));
    let _ = signal_hook::flag::register(SIGUSR1, stall.flag());
}

/// Spawn the simulated frame producer: records a frame every `interval_ms` into
/// the shared liveness tracker, but stops recording while the stall hook is
/// engaged — reproducing the zombie-encode condition (process alive, frames
/// stopped) the watchdog gate detects.
fn spawn_frame_producer(
    liveness: Arc<FrameLiveness>,
    stall: StallHook,
    term: Arc<AtomicBool>,
    interval_ms: u64,
    origin: Instant,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while !term.load(Ordering::Relaxed) {
            if !stall.is_engaged() {
                liveness.record(origin.elapsed().as_millis() as u64);
            }
            thread::sleep(Duration::from_millis(interval_ms.max(1)));
        }
    })
}

/// Sleep up to `ms`, returning early if shutdown is requested.
fn sleep_interruptible(ms: u64, term: &Arc<AtomicBool>) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline && !term.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(20));
    }
}
