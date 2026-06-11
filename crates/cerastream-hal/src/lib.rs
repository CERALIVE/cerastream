//! cerastream-hal — hardware abstraction layer.
//!
//! Selects the encoder element at startup (`nvv4l2h265enc`, `v4l2h264enc`,
//! `x264enc`, …) via a `match`-only dispatch table and wraps `GstDeviceMonitor`
//! for capture-device discovery. No dynamic plugin loading (learnings.md).
//!
//! Scaffold only — no selection logic yet (Task 25).

/// Build string combining the HAL version with its core dependency.
#[must_use]
pub fn version() -> String {
    format!(
        "hal {} (core {})",
        env!("CARGO_PKG_VERSION"),
        cerastream_core::version()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_reports_core() {
        assert!(version().contains("core 2026."));
    }
}
