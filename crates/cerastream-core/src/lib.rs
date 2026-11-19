//! cerastream-core — pipeline orchestration for the cerastream engine.
//!
//! Owns the programmatic GStreamer graph (no `gst_parse_launch`), the
//! `fallbackswitch` input switcher, and the appsink callback that hands encoded
//! buffers to `cerastream-transport`. See `docs/ARCHITECTURE.md` §1.
//!
//! Scaffold only — no engine code yet (Task 16 stands up empty-but-compiling
//! crates; the graph builder lands in later waves).

pub mod config;
pub mod graph;
pub mod journal_level;
pub mod liveness;
#[cfg(feature = "preview")]
pub mod preview;
pub mod sources;
pub mod switching;

/// Crate version (CalVer), surfaced so the bin can report a coherent build string.
#[must_use]
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_calver() {
        // Placeholder: proves the crate compiles and links. Real graph-builder
        // tests arrive with the engine implementation.
        assert!(version().starts_with("2026."));
    }
}
