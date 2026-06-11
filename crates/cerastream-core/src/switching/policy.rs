//! Failover policy for the switching engine.
//!
//! These knobs are owned by the switching layer rather than the global
//! [`Config`](crate::config::Config): they parameterize *how* the
//! [`SwitchEngine`](crate::switching::SwitchEngine) reacts to an on-air source
//! dying, independent of the `[switching] mode` the operator picked. The global
//! config carries the manual/auto [`InputMode`](crate::config::InputMode); this
//! carries the failover mechanics.
//!
//! The defaults encode the two load-bearing product rules (Task 25):
//!
//!   * **Failover timeout** — how long a missed-health window is tolerated before
//!     the active source is declared failed and the program fails over. Matches
//!     the PoC A `fallbackswitch timeout=200ms` measurement (Task 2 PoC report).
//!   * **No auto-switch-back (sticky)** — when a failed-over source recovers, the
//!     engine raises an operator-visible event but **does not** switch the
//!     program back. A switch-back is always an explicit operator decision.

/// Default failover timeout in milliseconds.
///
/// A source that produces no frame within this window after a missed health
/// check is declared failed and the program fails over to the fallback. The
/// Task 2 PoC measured a ~275 ms recovery with this timeout (`timeout` + one
/// detection cycle), well inside an operator-visible budget.
pub const DEFAULT_FAILOVER_TIMEOUT_MS: u64 = 200;

/// Which source the engine fails over to when the on-air source dies.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FallbackKind {
    /// Fail over to the next eligible (pre-rolled, [`Standby`]) source in
    /// priority order. This is the default — a hot standby capture leg.
    ///
    /// [`Standby`]: crate::switching::SourceState::Standby
    #[default]
    NextPriority,
    /// Fail over to a specific designated source id (e.g. a synthetic test
    /// pattern leg held hot expressly as the safety net).
    Designated(String),
}

/// Failover behaviour for the [`SwitchEngine`](crate::switching::SwitchEngine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchPolicy {
    /// Grace window before an unhealthy on-air source is declared dead and the
    /// program fails over. Milliseconds.
    pub failover_timeout_ms: u64,
    /// Where the program goes when the on-air source dies.
    pub fallback: FallbackKind,
    /// When a failed-over source recovers, switch the program back to it
    /// automatically. **Defaults to `false`** — the sticky rule. Task 25 forbids
    /// flipping this on by default; a switch-back is an explicit operator action.
    pub auto_switch_back: bool,
}

impl Default for SwitchPolicy {
    fn default() -> Self {
        Self {
            failover_timeout_ms: DEFAULT_FAILOVER_TIMEOUT_MS,
            fallback: FallbackKind::default(),
            auto_switch_back: false,
        }
    }
}

impl SwitchPolicy {
    /// A sticky, next-priority failover policy with a custom timeout.
    #[must_use]
    pub fn with_timeout(failover_timeout_ms: u64) -> Self {
        Self {
            failover_timeout_ms,
            ..Self::default()
        }
    }

    /// Fail over to a specific designated source id (the test-pattern safety net).
    #[must_use]
    pub fn designated(mut self, id: impl Into<String>) -> Self {
        self.fallback = FallbackKind::Designated(id.into());
        self
    }
}
