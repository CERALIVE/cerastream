//! Wire/runtime constants for the cerastream control IPC.
//!
//! These mirror the public contract literals in the `@ceralive/cerastream`
//! npm package (`bindings/typescript/src/constants.ts`). The JSON shape on the
//! wire is the contract (ADR-0002), so these values MUST stay in lockstep with
//! the TS package. The conformance fixtures (`tests/conformance.rs`) are the
//! cross-language guard that they have not drifted.

/// JSON-RPC handshake protocol major. Bumped only on a breaking schema change
/// (ADR-0002 §4). Mirrors `PROTOCOL_VERSION` in the TS bindings.
pub const PROTOCOL_VERSION: &str = "cerastream-ipc/1";

/// `@ceralive/cerastream` schema version (npm semver = schema source of truth,
/// ADR-0002 §4). Mirrors `SCHEMA_VERSION` in the TS bindings (`package.json`).
pub const SCHEMA_VERSION: &str = "0.3.0";

/// Runtime dir holding both control + preview sockets. systemd provisions it via
/// `RuntimeDirectory=cerastream`. Mirrors `DEFAULT_IPC_DIR`.
pub const DEFAULT_IPC_DIR: &str = "/run/cerastream";

/// Env override for the IPC dir (tests/dev). Defaults to [`DEFAULT_IPC_DIR`].
/// Mirrors `IPC_DIR_ENV`.
pub const IPC_DIR_ENV: &str = "CERASTREAM_IPC_DIR";

/// Control-plane socket basename (JSON-RPC 2.0 / NDJSON). Mirrors `CONTROL_SOCKET_NAME`.
pub const CONTROL_SOCKET_NAME: &str = "control.sock";

/// Preview socket basename (length-prefixed binary frames). Mirrors `PREVIEW_SOCKET_NAME`.
pub const PREVIEW_SOCKET_NAME: &str = "preview.sock";

/// Default control-plane socket path. Mirrors `CONTROL_SOCKET_PATH`.
pub const CONTROL_SOCKET_PATH: &str = "/run/cerastream/control.sock";

/// Default binary preview socket path. Mirrors `PREVIEW_SOCKET_PATH`.
pub const PREVIEW_SOCKET_PATH: &str = "/run/cerastream/preview.sock";

/// Per-line framing cap (ADR-0002 §1): a line longer than this is a fatal framing
/// error that closes the connection. Mirrors `MAX_LINE_BYTES` (1 MiB).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Upper bound (ms) for `reload-config.audio.delay_ms`. Mirrors `AUDIO_DELAY_MAX_MS`
/// in the TS bindings and CeraUI's `AUDIO_DELAY_MAX` (`streaming.schema.ts`).
pub const AUDIO_DELAY_MAX_MS: u32 = 2000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_path_is_dir_plus_name() {
        assert_eq!(
            CONTROL_SOCKET_PATH,
            format!("{DEFAULT_IPC_DIR}/{CONTROL_SOCKET_NAME}")
        );
        assert_eq!(
            PREVIEW_SOCKET_PATH,
            format!("{DEFAULT_IPC_DIR}/{PREVIEW_SOCKET_NAME}")
        );
    }

    #[test]
    fn line_cap_is_one_mib() {
        assert_eq!(MAX_LINE_BYTES, 1_048_576);
    }
}
