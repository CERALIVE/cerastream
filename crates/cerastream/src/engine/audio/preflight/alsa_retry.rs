//! Bounded retry for a BUSY ALSA capture open — the seam that stops the engine's
//! own idle-meter handoff from being reported as an invalid operator config.

use std::thread;
use std::time::{Duration, Instant};

use cerastream_ipc::error::EngineError;

/// How long a BUSY capture open keeps being retried, and the pause between tries.
///
/// The card the audio pre-flight opens is normally one THIS process released
/// moments earlier: the always-on idle meter (ADR-0007) holds the operator's
/// selected card while idle, and `start` hands it back via
/// `AudioMeter::begin_stream` before the program graph is built. That handoff is
/// acknowledged when GStreamer reports the sidecar pipeline reached NULL — which
/// is NOT the same instant the kernel frees the PCM substream, and ALSA capture
/// is exclusive.
///
/// A single-shot pre-flight therefore reads OUR OWN release lag as a verdict and
/// fails with `cerastream.params.invalid`, which CeraUI classifies
/// `start_invalid` / NOT retriable. Sized for a handoff, not for waiting out a
/// foreign owner: a card genuinely held by another process still fails, 1.5 s later.
pub(crate) const ALSA_BUSY_RETRY_WINDOW: Duration = Duration::from_millis(1500);
pub(crate) const ALSA_BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Drive `attempt` until it succeeds or `window` elapses, pausing `interval`
/// between tries.
///
/// The LAST failure is returned verbatim, so the caller's typed error (and the
/// `audio-device-unavailable:` wire prefix CeraUI matches on) is preserved. The
/// happy path costs exactly one call and no sleep.
pub(crate) fn retry_while_unavailable<F>(
    window: Duration,
    interval: Duration,
    mut attempt: F,
) -> Result<(), EngineError>
where
    F: FnMut() -> Result<(), EngineError>,
{
    let deadline = Instant::now() + window;
    loop {
        let failure = match attempt() {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if !matches!(&failure, EngineError::ParamsInvalid(reason) if reason.starts_with("audio-device-unavailable:"))
            || Instant::now() + interval >= deadline
        {
            return Err(failure);
        }
        thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn busy() -> EngineError {
        EngineError::ParamsInvalid(
            "audio-device-unavailable: ALSA capture device 'hw:CARD=DJIPocket3' is busy or unavailable"
                .to_string(),
        )
    }

    #[test]
    fn a_card_released_by_our_own_handoff_is_reopened_not_rejected() {
        let calls = Cell::new(0);
        let outcome = retry_while_unavailable(
            Duration::from_millis(500),
            Duration::from_millis(10),
            || {
                calls.set(calls.get() + 1);
                if calls.get() < 3 {
                    return Err(busy());
                }
                Ok(())
            },
        );

        assert!(outcome.is_ok(), "a transient busy must not fail the start");
        assert_eq!(calls.get(), 3, "the probe must be retried, not judged once");
    }

    #[test]
    fn a_card_held_by_a_foreign_owner_still_fails_with_the_typed_error() {
        let calls = Cell::new(0);
        let outcome = retry_while_unavailable(
            Duration::from_millis(120),
            Duration::from_millis(20),
            || {
                calls.set(calls.get() + 1);
                Err(busy())
            },
        );

        let err = outcome.expect_err("a permanently busy card must still fail");
        assert!(
            err.to_string().contains("audio-device-unavailable"),
            "the wire prefix CeraUI matches on must survive the retry: {err}"
        );
        assert!(calls.get() > 1, "the window must be spent before failing");
    }

    #[test]
    fn an_available_card_costs_exactly_one_attempt() {
        let calls = Cell::new(0);
        let outcome =
            retry_while_unavailable(ALSA_BUSY_RETRY_WINDOW, ALSA_BUSY_RETRY_INTERVAL, || {
                calls.set(calls.get() + 1);
                Ok(())
            });

        assert!(outcome.is_ok());
        assert_eq!(calls.get(), 1, "the happy path must add no latency");
    }
}
