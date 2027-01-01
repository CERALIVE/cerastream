//! cerastream-ipc — the public control plane (ADR-0002).
//!
//! A JSON-RPC 2.0 / NDJSON server over `/run/cerastream/control.sock`.
//! The `serde` types here and `docs/adr/schema.md` define the wire contract.
//! `tests/conformance.rs` emits the fixtures used by the CeraUI Zod mirror:
//! <https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream>.
//!
//! The crate is **standalone**: it defines the [`EngineControl`] seam and does NOT
//! depend on `cerastream-core`. The engine (Task 29) implements `EngineControl`, so
//! the dependency edge points core → ipc — there is no business logic here, only
//! framing, dispatch, and event fan-out. See `docs/adr/ADR-0002-control-ipc.md` and
//! `docs/adr/schema.md`.

pub mod audio_level;
pub mod bus;
pub mod capture_device;
pub mod codec;
pub mod config_change;
pub mod constants;
pub mod device_class;
pub mod dispatch;
pub mod engine;
pub mod error;
pub mod events;
pub mod messages;
pub mod mic_routes;
pub mod protocol;
pub mod server;
pub mod session_switch;
pub mod start_attempt;
pub mod stream_history;

pub use audio_level::{
    AudioInputLevel, MeterOwner, MeterSourceIdentity, MeterUnavailableReason, AUDIO_LEVEL_FLOOR_DB,
};
pub use bus::EventBus;
pub use dispatch::{handle_method, Dispatch, DispatchError, HandshakeConfig};
pub use engine::EngineControl;
pub use error::{EngineError, ProcessErrorCode, ProcessErrorSource, RpcErrorCode};
pub use events::{Event, EventEnvelope};
pub use server::{bind_at, control_socket_path, IpcServer};

/// Crate version (CalVer). Surfaced so the bin can report a coherent build string.
#[must_use]
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Identity shared by this process's hello replies and persisted authority facts.
#[must_use]
pub fn instance_id() -> uuid::Uuid {
    static ID: std::sync::OnceLock<uuid::Uuid> = std::sync::OnceLock::new();
    *ID.get_or_init(uuid::Uuid::new_v4)
}

#[cfg(test)]
#[path = "../../../tests/calver.rs"]
mod calver;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_calver() {
        assert!(calver::is_release_calver(version()), "{}", version());
    }

    #[test]
    fn release_calver_accepts_future_years_but_not_old_or_malformed_versions() {
        for valid in ["2027.1.0", "2028.12.10"] {
            assert!(calver::is_release_calver(valid), "{valid}");
        }
        for invalid in [
            "2026.12.99",
            "20270.1.0",
            "202x.1.0",
            "2027.0.0",
            "2027.01.0",
            "2027.13.0",
            "2027.1",
            "2027.1.",
            "2027.1.01",
            "2027.1.x",
            "2027.1.0-beta.1",
            "2027.1.0.1",
        ] {
            assert!(!calver::is_release_calver(invalid), "{invalid}");
        }
    }
}
