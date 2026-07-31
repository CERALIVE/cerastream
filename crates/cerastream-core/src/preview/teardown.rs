//! Per-connection preview timing knobs and the token-superseded idle-teardown
//! debounce (Task 27, Todo 10 item 5). Pure and timer-free so the cancel/expiry
//! decision is unit-testable without tokio.

use std::time::Duration;

/// Server-issued liveness ping cadence. A healthy preview viewer is application
/// *silent* after `start` — it just renders the video it receives — so a dead or
/// stale peer (a killed browser, a frozen tab) is detected by a missed pong
/// deadline, NEVER by inbound inactivity (Todo 10 item 5).
const PREVIEW_PING_INTERVAL: Duration = Duration::from_secs(5);

/// A peer that answers no ping within this deadline is evicted and counts as a
/// disconnect. ~10 s so a killed browser frees its consumer slot promptly and the
/// idle pipeline can tear down (eviction + debounce ≈ 12 s to pipeline-NULL).
const PREVIEW_PONG_DEADLINE: Duration = Duration::from_secs(10);

/// The last consumer leaving tears the idle pipeline to NULL after only this short
/// debounce — long enough solely to coalesce an *instant re-dial*. The 30 s
/// "stopped watching" grace lives in the CLIENT (Todo 11); the engine keeps NO
/// stacked server-side grace (Todo 10 item 5: single-owner teardown).
const IDLE_TEARDOWN_DEBOUNCE: Duration = Duration::from_secs(2);

/// How long a consumer may wait for its decoder init before the server reports
/// that the tier could not be initialised. A healthy leg delivers one in ~300 ms
/// (measured on a Rock 5B+, both tiers), so this is ~16× headroom: it fires only
/// when the init is genuinely never coming. Silence past this point is the one
/// forbidden preview outcome — an operator stuck on "Connecting…" forever with
/// nothing for the tier ladder to descend on.
const PREVIEW_INIT_DEADLINE: Duration = Duration::from_secs(5);

/// Per-connection preview timing knobs (server ping cadence, pong deadline, idle
/// teardown debounce, decoder-init deadline). Production uses
/// [`PreviewTimings::default`]; tests inject short values to exercise eviction,
/// teardown and the init deadline deterministically.
#[derive(Debug, Clone, Copy)]
pub struct PreviewTimings {
    pub ping_interval: Duration,
    pub pong_deadline: Duration,
    pub teardown_debounce: Duration,
    pub init_deadline: Duration,
}

impl Default for PreviewTimings {
    fn default() -> Self {
        Self {
            ping_interval: PREVIEW_PING_INTERVAL,
            pong_deadline: PREVIEW_PONG_DEADLINE,
            teardown_debounce: IDLE_TEARDOWN_DEBOUNCE,
            init_deadline: PREVIEW_INIT_DEADLINE,
        }
    }
}

/// Token-superseded debounce for the last-consumer idle teardown. Each last-leave
/// issues a token that fires after the debounce; a re-connect cancels it, and a
/// later leave issues a *newer* token that supersedes any older one.
#[derive(Debug, Default)]
pub(crate) struct TeardownDebounce {
    pending: Option<u64>,
    next: u64,
}

impl TeardownDebounce {
    /// The last consumer left: issue a teardown token to fire after the debounce.
    pub(crate) fn schedule(&mut self) -> u64 {
        let token = self.next;
        self.next += 1;
        self.pending = Some(token);
        token
    }

    /// A consumer (re)connected: cancel any pending teardown (an instant re-dial
    /// keeps the still-warm idle pipeline).
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    /// The scheduled task woke with `token`: is it still the current teardown (not
    /// cancelled by a re-dial nor superseded by a later leave)?
    pub(crate) fn should_fire(&self, token: u64) -> bool {
        self.pending == Some(token)
    }

    /// Consume the fire so a duplicate wake cannot tear down twice.
    pub(crate) fn fired(&mut self, token: u64) {
        if self.pending == Some(token) {
            self.pending = None;
        }
    }
}

/// Server-side state shared across a preview server's connections: the last applied
/// device id (reused when a reconnect omits `input_id`) and the idle-teardown
/// debounce. Guarded by a fast sync mutex, never held across an `.await`.
#[derive(Default)]
pub(crate) struct PreviewShared {
    pub(crate) last_input_id: Option<String>,
    pub(crate) teardown: TeardownDebounce,
    /// The shared leg is activated across a whole consumer span, extended by the
    /// teardown debounce — so a re-dial within the window reuses the warm pipeline
    /// instead of re-activating. Cleared only when the debounced teardown fires.
    pub(crate) leg_active: bool,
}

#[cfg(test)]
mod tests {
    use super::TeardownDebounce;

    #[test]
    fn teardown_debounce_fires_only_the_current_uncancelled_token() {
        let mut d = TeardownDebounce::default();

        // A scheduled teardown fires when its token wakes uncancelled.
        let t0 = d.schedule();
        assert!(d.should_fire(t0), "a fresh teardown fires on wake");

        // A re-dial cancels it: the scheduled wake is now a no-op.
        d.cancel();
        assert!(
            !d.should_fire(t0),
            "an instant re-dial cancels the teardown"
        );

        // A later leave supersedes an older still-pending token.
        let t1 = d.schedule();
        let t2 = d.schedule();
        assert!(!d.should_fire(t1), "an older token is superseded");
        assert!(d.should_fire(t2), "only the newest token fires");

        // Firing consumes it, so a duplicate wake cannot tear down twice.
        d.fired(t2);
        assert!(!d.should_fire(t2), "a fired teardown does not fire again");
    }
}
