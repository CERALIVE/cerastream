//! One on-demand card re-enumeration; registry notifications own the bounded wait.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cerastream_core::config::AudioBackend;
use cerastream_core::sources::{kernel_alsa_card_id, DeviceRegistry};
use cerastream_ipc::error::EngineError;

use super::{audio_device_unavailable, PROGRAM_AUDIO_PREFLIGHT_TIMEOUT};

const HELPER: &str = "/usr/libexec/ceralive/ceralive-audio-reprobe";

type CommandRunner<'a> = dyn Fn(&Path, &str, Duration) -> std::io::Result<()> + 'a;

pub(super) struct Reprobe<'a> {
    pub(super) cards: &'a str,
    pub(super) helper: &'a Path,
    pub(super) runner: &'a CommandRunner<'a>,
    pub(super) deadline: Instant,
}

fn candidate_id(selection: &str, cards: &str, helper: &Path) -> Option<String> {
    let id = kernel_alsa_card_id(selection, cards)?;
    if id.is_empty()
        || id.len() > 32
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    let metadata = helper.metadata().ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(id)
}

pub(crate) fn can_reprobe(selection: &str) -> bool {
    let cards = std::fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    candidate_id(selection, &cards, Path::new(HELPER)).is_some()
}

pub(super) fn resolve(
    selection: &str,
    registry: &Mutex<DeviceRegistry>,
) -> Result<(String, Duration), EngineError> {
    let deadline = Instant::now() + PROGRAM_AUDIO_PREFLIGHT_TIMEOUT;
    let cards = std::fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    resolve_with_reprobe(
        selection,
        registry,
        &Reprobe {
            cards: &cards,
            helper: Path::new(HELPER),
            runner: &run_helper,
            deadline,
        },
    )
}

pub(super) fn resolve_with_reprobe(
    selection: &str,
    registry: &Mutex<DeviceRegistry>,
    reprobe: &Reprobe<'_>,
) -> Result<(String, Duration), EngineError> {
    let unavailable = || audio_device_unavailable(AudioBackend::Pipewire, selection);
    let target = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pipewire_target(selection);
    let remaining = || reprobe.deadline.saturating_duration_since(Instant::now());
    if let Some(target) = target {
        return Ok((target, remaining()));
    }
    let id = candidate_id(selection, reprobe.cards, reprobe.helper).ok_or_else(unavailable)?;
    (reprobe.runner)(reprobe.helper, &id, remaining()).map_err(|_| unavailable())?;
    let target = DeviceRegistry::wait_for_pipewire_target(registry, selection, remaining())
        .ok_or_else(unavailable)?;
    Ok((target, remaining()))
}

pub(super) fn run_helper(helper: &Path, id: &str, budget: Duration) -> std::io::Result<()> {
    if budget.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "audio open budget exhausted",
        ));
    }
    let status = Command::new("/usr/bin/timeout")
        .arg("--signal=KILL")
        .arg(format!("{:.9}s", budget.as_secs_f64()))
        .arg(helper)
        .arg(id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("audio card re-probe failed"))
    }
}
