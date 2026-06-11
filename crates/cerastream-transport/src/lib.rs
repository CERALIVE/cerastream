//! cerastream-transport — the encoder ↔ transport boundary (ADR-0001).
//!
//! Will hold the `Transport` trait (`start`/`send`/`stats`/`stop`) and its
//! concrete impls: `SrtDirect`, `SrtlaFeed` (loopback into `srtla_send`), `Rtmp`,
//! and the uninhabited `Rist` seam. The hand-rolled `bindgen` libsrt FFI layer
//! (generated in `build.rs` from `pkg-config srt`, SONAME `libsrt.so.1.5`) lives
//! here. See `docs/adr/ADR-0001-transport-boundary.md`.
//!
//! Scaffold only — no FFI or trait impls yet (Task 24/26).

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
