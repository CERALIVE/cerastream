//! Input-switching engine: a `fallbackswitch`-backed, glitch-free source switcher
//! with a typed state machine and a sticky failover policy.
//!
//! Layers:
//!
//!   * [`state`] — the pure per-source state machine (Diagram 3). No GStreamer;
//!     deterministic; the full transition matrix is enumerated in
//!     `tests/switching_state.rs`.
//!   * [`policy`] — the failover [`SwitchPolicy`]: failover timeout, designated
//!     fallback, and the **no-auto-switch-back** (sticky) rule.
//!   * [`engine`] — the [`SwitchEngine`] orchestrator. Tracks every source's
//!     [`SourceState`], drives manual `switch-input` switches and automatic
//!     failover, and emits ordered [`SwitchEvent`]s (`SourceLost` then
//!     `SwitchOccurred`). Pure logic — no GStreamer — so it is fully unit tested.
//!   * [`graph`] (`gst` feature) — the live [`SwitchGraph`]: N caps-normalized
//!     source legs into one `fallbackswitch`, a typed `active-pad` actuator, and
//!     a pad-probe `switch_gap_ms` meter. The encoder never renegotiates on a
//!     switch because every leg presents identical caps.

pub mod engine;
pub mod policy;
pub mod state;

#[cfg(feature = "gst")]
pub mod graph;

pub use engine::{SwitchEngine, SwitchEvent, SwitchReason};
pub use policy::{FallbackKind, SwitchPolicy, DEFAULT_FAILOVER_TIMEOUT_MS};
pub use state::{is_legal, transition, SourceState, SwitchError, Trigger, LEGAL_TRANSITIONS};

#[cfg(feature = "gst")]
pub use graph::{SwitchGraph, SwitchGraphBuilder, SwitchSample, DEFAULT_OUTPUT_CAPS};
