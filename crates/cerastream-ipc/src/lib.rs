//! cerastream-ipc — the public control plane (ADR-0002).
//!
//! Will host the JSON-RPC 2.0 / NDJSON server over
//! `/run/cerastream/control.sock` and the binary preview socket at
//! `/run/cerastream/preview.sock`. The Tokio async runtime lives here. The wire
//! schema is the public contract shipped as `@ceralive/cerastream`
//! (`bindings/typescript`); see `docs/adr/ADR-0002-control-ipc.md` and
//! `docs/adr/schema.md`.
//!
//! Scaffold only — no server yet (Task 22/31).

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
