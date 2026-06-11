//! Frame-production liveness tracker — the zombie-encode detector.
//!
//! This is a faithful Rust port of ceracoder's `src/gst/frame_liveness.c`
//! (ADR-0005 device supervision model). It is the PURE, testable core of the
//! "frame production" health signal: the encoder pipeline can wedge in a state
//! where the process is alive and the SRT link is up, yet no encoded frames are
//! produced (capture stall, encoder hang). Process liveness alone cannot see
//! this — only "are buffers still advancing through appsink" can.
//!
//! The tracker stores two things, updated cheaply once per produced frame
//! (appsink buffer) from the GStreamer streaming thread:
//!   - a monotonic-clock timestamp of the most recent frame, and
//!   - a cumulative frame counter.
//!
//! A reader on the supervision side (the systemd watchdog ping in the
//! `cerastream` bin) asks [`FrameLiveness::advancing_at`]: `true` while a frame
//! has arrived within the stall threshold, `false` once production has stalled
//! for `>= threshold` ms. The watchdog ping is gated on this, so a zombie-encode
//! stops petting `WatchdogSec` and systemd respawns the process — there is no
//! independent restart authority in the engine (ADR-0005).
//!
//! ## Cross-thread safety
//!
//! The producer ([`FrameLiveness::record`]) and the reader
//! ([`FrameLiveness::advancing_at`] / [`FrameLiveness::count`]) run on different
//! threads, so the two shared scalars are relaxed atomics. Relaxed ordering is
//! sufficient — we only need a coherent per-field view of a timestamp and a
//! counter, not ordering against other memory. On the target (aarch64 Jetson
//! Nano) these compile to plain aligned load/store, so the per-frame cost is a
//! store + an increment (no lock, no syscall) — matching the C hot path.
//!
//! This module has NO dependency on GStreamer or a real clock: `now_ms` is an
//! injected parameter, so the stall math and threshold timing are unit-tested
//! deterministically (no sleeping). It deliberately compiles **without** the
//! `gst` feature so the supervision logic and its tests are hermetic.

use std::sync::atomic::{AtomicU64, Ordering};

/// Default stall threshold: no produced frame for this many ms => not advancing
/// (zombie-encode). 3s comfortably exceeds a single frame interval at any sane
/// framerate (>=1 fps) yet reacts well within a typical `WatchdogSec` window.
/// Matches `FRAME_LIVENESS_DEFAULT_STALL_MS` in ceracoder.
pub const DEFAULT_STALL_MS: u64 = 3000;

/// Frame-production liveness tracker (see module docs).
#[derive(Debug)]
pub struct FrameLiveness {
    /// Cumulative produced frames (health counter).
    frame_count: AtomicU64,
    /// Monotonic ms of the most recent frame (or the init baseline).
    last_frame_ms: AtomicU64,
    /// Write-once at construction; read-only thereafter.
    stall_threshold_ms: u64,
}

impl FrameLiveness {
    /// Construct the tracker.
    ///
    /// * `stall_threshold_ms` — `0` selects [`DEFAULT_STALL_MS`], mirroring the C
    ///   init convention (callers that do not override the knob get the default).
    /// * `now_ms` — current monotonic clock; seeds `last_frame_ms` so the interval
    ///   from startup to the first frame is itself bounded by the threshold. A
    ///   pipeline that never produces a first frame is flagged stalled after the
    ///   grace window, exactly like a mid-stream stall (no special-casing).
    #[must_use]
    pub fn new(stall_threshold_ms: u64, now_ms: u64) -> Self {
        Self {
            frame_count: AtomicU64::new(0),
            last_frame_ms: AtomicU64::new(now_ms),
            stall_threshold_ms: if stall_threshold_ms != 0 {
                stall_threshold_ms
            } else {
                DEFAULT_STALL_MS
            },
        }
    }

    /// Record one produced frame at monotonic time `now_ms`.
    ///
    /// Called once per appsink buffer from the streaming thread. Intentionally
    /// minimal: one relaxed atomic store + one relaxed atomic increment, no
    /// allocation or syscall.
    pub fn record(&self, now_ms: u64) {
        self.frame_count.fetch_add(1, Ordering::Relaxed);
        self.last_frame_ms.store(now_ms, Ordering::Relaxed);
    }

    /// `true` iff a frame has been produced within the last `stall_threshold_ms`
    /// as of `now_ms` (strictly: `now_ms - last_frame_ms < threshold`).
    ///
    /// At exactly the threshold the stream is considered stalled (returns
    /// `false`). A non-monotonic `now_ms` earlier than `last_frame_ms` is treated
    /// as "fresh" (advancing) rather than reporting a spurious stall — the
    /// producer and reader threads are unsynchronized.
    #[must_use]
    pub fn advancing_at(&self, now_ms: u64) -> bool {
        let last = self.last_frame_ms.load(Ordering::Relaxed);
        // Defend against a non-monotonic / racing now_ms that predates the last
        // recorded frame: that is not evidence of a stall, so report advancing.
        if now_ms <= last {
            return true;
        }
        (now_ms - last) < self.stall_threshold_ms
    }

    /// Cumulative count of produced frames since construction.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.frame_count.load(Ordering::Relaxed)
    }

    /// Monotonic ms of the most recently produced frame (or the init baseline if
    /// no frame has been produced yet).
    #[must_use]
    pub fn last_frame_ms(&self) -> u64 {
        self.last_frame_ms.load(Ordering::Relaxed)
    }

    /// The configured stall threshold in ms (resolved default included).
    #[must_use]
    pub fn threshold_ms(&self) -> u64 {
        self.stall_threshold_ms
    }
}
