//! cerastream-bitrate — the 20 ms bitrate-control loop.
//!
//! Hosts the adaptive / AIMD / fixed balancers ported from ceracoder's
//! `src/core/`. Reads `TransportStats` from `dyn Transport` (non-blocking) and
//! writes the `bitrate` property back to the HAL-selected encoder element. The
//! ≥300 Kbps floor is a controller invariant (docs/notes/cloud-obs-compat.md §4,
//! EC8). See `docs/ARCHITECTURE.md` §5.
//!
//! Scaffold only — no balancer logic yet (Task 24).

/// Crate version (CalVer).
#[must_use]
pub fn version() -> &'static str {
    let _core = cerastream_core::version();
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_calver() {
        assert!(version().starts_with("2026."));
    }
}
