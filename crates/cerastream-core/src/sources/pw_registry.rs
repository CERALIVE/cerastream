//! Bounded observation of the service daemon, independent of GStreamer's cached core.

use std::io::Read;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const MAX_DUMP: u64 = 4 * 1024 * 1024;

/// Resolve the ordinary PipeWire endpoint used by the engine.
#[must_use]
pub fn service_socket() -> Option<PathBuf> {
    let remote = std::env::var("PIPEWIRE_REMOTE").unwrap_or_else(|_| "pipewire-0".into());
    let socket = if remote.starts_with('/') {
        PathBuf::from(remote)
    } else {
        if remote
            .bytes()
            .any(|b| !b.is_ascii_alphanumeric() && b != b'-' && b != b'_')
        {
            return None;
        }
        ["PIPEWIRE_RUNTIME_DIR", "XDG_RUNTIME_DIR", "USERPROFILE"]
            .iter()
            .find_map(std::env::var_os)
            .map_or_else(|| PathBuf::from("/run/pipewire"), PathBuf::from)
            .join(remote)
    };
    (socket.is_absolute() && socket.metadata().ok()?.file_type().is_socket()).then_some(socket)
}

/// Reject truncated or oversized snapshots, including offline route fixtures.
pub fn read_bounded(input: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(MAX_DUMP + 1).read_to_end(&mut bytes).ok()?;
    (u64::try_from(bytes.len()).ok()? <= MAX_DUMP).then_some(bytes)
}

/// A failed observer is not evidence of an empty daemon.
#[must_use]
pub fn dump(socket: &Path, remaining: Duration) -> Option<Vec<u8>> {
    // A timeout rounded to zero would disable the limit.
    if remaining.as_micros() == 0 {
        return None;
    }
    let mut child = Command::new("/usr/bin/timeout")
        .args([
            "-s",
            "KILL",
            &format!("{:.6}s", remaining.as_secs_f64()),
            "/usr/bin/pw-dump",
        ])
        .env("PIPEWIRE_REMOTE", socket)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let bytes = child.stdout.take().and_then(read_bounded);
    child.wait().ok()?.success().then_some(bytes)?
}
