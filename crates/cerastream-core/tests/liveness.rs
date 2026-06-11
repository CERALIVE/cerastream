//! Liveness tests transcribed 1:1 from ceracoder's `tests/test_frame_liveness.c`
//! (ADR-0005, Task 12). Each `#[test]` below maps to one cmocka case:
//!
//! | cmocka case (test_frame_liveness.c)   | cargo test (this file)              |
//! |---------------------------------------|-------------------------------------|
//! | test_healthy_stream_advancing         | healthy_stream_advancing            |
//! | test_stalled_pipeline_flagged         | stalled_pipeline_flagged            |
//! | test_threshold_timing_boundary        | threshold_timing_boundary           |
//! | test_zero_threshold_uses_default      | zero_threshold_uses_default         |
//! | test_startup_grace_then_stall         | startup_grace_then_stall            |
//! | test_non_monotonic_now_is_fresh       | non_monotonic_now_is_fresh          |
//! | test_counter_monotonic                | counter_monotonic                   |
//!
//! These exercise the PURE zombie-encode detector with an injected monotonic
//! clock and no GStreamer: a healthy stream reports advancing frames, a stalled
//! pipeline (process alive, frames stopped) is flagged not-advancing once the
//! stall threshold elapses, and the threshold boundary is exact. Time is a
//! parameter, so the N-ms timing is verified deterministically without sleeping.

use cerastream_core::liveness::{FrameLiveness, DEFAULT_STALL_MS};

/// A healthy stream reports advancing frames.
///
/// Frames recorded at the nominal interval keep `advancing_at()` true across the
/// whole run; the cumulative counter tracks every produced frame.
#[test]
fn healthy_stream_advancing() {
    let fl = FrameLiveness::new(DEFAULT_STALL_MS, 0);

    // 30 fps => ~33 ms/frame, well inside the 3000 ms threshold.
    let mut now: u64 = 0;
    for _ in 0..300 {
        now += 33;
        fl.record(now);
        assert!(fl.advancing_at(now));
        // Still advancing a short time after the most recent frame.
        assert!(fl.advancing_at(now + 100));
    }

    assert_eq!(fl.count(), 300);
    assert_eq!(fl.last_frame_ms(), now);
}

/// A stalled pipeline is flagged not-advancing after N ms.
///
/// The zombie-encode case: frames flow, then stop while the process stays alive.
/// `advancing_at()` stays true through the threshold window, then flips false
/// once the gap reaches the threshold — that is the signal the watchdog ping is
/// gated on.
#[test]
fn stalled_pipeline_flagged() {
    let threshold = DEFAULT_STALL_MS; // 3000
    let fl = FrameLiveness::new(threshold, 0);

    // Last frame produced at t=5000, then the encoder wedges.
    let last: u64 = 5000;
    fl.record(last);
    assert!(fl.advancing_at(last));

    // Within the window: still considered healthy.
    assert!(fl.advancing_at(last + 1));
    assert!(fl.advancing_at(last + (threshold - 1)));

    // At/after the threshold: stalled.
    assert!(!fl.advancing_at(last + threshold));
    assert!(!fl.advancing_at(last + threshold + 1));
    assert!(!fl.advancing_at(last + 10 * threshold));

    // A fresh frame after the stall clears it again (recovery is observable).
    fl.record(last + 10 * threshold);
    assert!(fl.advancing_at(last + 10 * threshold));
}

/// The N-ms threshold boundary is exact.
///
/// gap < threshold => advancing; gap >= threshold => stalled. Verified at the
/// default and custom thresholds so the timing is not hard-coded to one value.
#[test]
fn threshold_timing_boundary() {
    for &th in &[DEFAULT_STALL_MS, 1000, 250, 500] {
        let fl = FrameLiveness::new(th, 0);
        assert_eq!(fl.threshold_ms(), th);

        let last: u64 = 1000;
        fl.record(last);

        // Largest gap that is still healthy.
        assert!(fl.advancing_at(last + (th - 1)));
        // Exactly the threshold is already a stall.
        assert!(!fl.advancing_at(last + th));
    }
}

/// A zero threshold resolves to the shipped default.
///
/// Mirrors the init convention used elsewhere (pass 0 => default), so callers
/// that do not override the env knob get [`DEFAULT_STALL_MS`].
#[test]
fn zero_threshold_uses_default() {
    let fl = FrameLiveness::new(0, 0);
    assert_eq!(fl.threshold_ms(), DEFAULT_STALL_MS);
}

/// The startup grace bounds time-to-first-frame.
///
/// Before any frame is produced the init baseline acts as the "last activity"
/// time, so a pipeline that never emits a first frame is flagged stalled after
/// the same threshold as a mid-stream stall (no special-casing required).
#[test]
fn startup_grace_then_stall() {
    let threshold = DEFAULT_STALL_MS;
    let start: u64 = 10000;
    let fl = FrameLiveness::new(threshold, start);

    assert_eq!(fl.count(), 0);

    // During the grace window (no frame yet) we still report advancing so the
    // watchdog keeps being pet through normal startup.
    assert!(fl.advancing_at(start));
    assert!(fl.advancing_at(start + (threshold - 1)));

    // First frame never arrives: stalled once the grace window elapses.
    assert!(!fl.advancing_at(start + threshold));

    // A first frame inside the grace window clears it and counts.
    fl.record(start + 500);
    assert_eq!(fl.count(), 1);
    assert!(fl.advancing_at(start + 500 + (threshold - 1)));
}

/// A non-monotonic / racing reader clock never reports a spurious stall.
///
/// The producer (streaming thread) and reader (supervision loop) are
/// unsynchronized; a `now_ms` sampled at or before the last recorded frame must
/// be treated as fresh rather than as a giant backwards gap.
#[test]
fn non_monotonic_now_is_fresh() {
    let fl = FrameLiveness::new(DEFAULT_STALL_MS, 0);

    fl.record(100_000);
    assert!(fl.advancing_at(100_000)); // equal
    assert!(fl.advancing_at(99_999)); // earlier
    assert!(fl.advancing_at(0)); // far earlier
}

/// The frame counter is monotonic and matches the number of records.
#[test]
fn counter_monotonic() {
    let fl = FrameLiveness::new(DEFAULT_STALL_MS, 0);
    assert_eq!(fl.count(), 0);

    let mut now: u64 = 0;
    let mut prev: u64 = 0;
    for i in 1..=1000u64 {
        now += 16;
        fl.record(now);
        let c = fl.count();
        assert_eq!(c, i);
        assert!(c > prev);
        prev = c;
    }
}
