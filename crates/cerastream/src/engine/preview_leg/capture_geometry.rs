//! The capture geometry the IDLE preview follows.
//!
//! The idle preview builds its own capture→encode pipeline off the applied
//! device. It used to build that pipeline's source leg from `Overrides::default()`,
//! which emits NO capsfilter at all (`sources::spec::h264_caps(None, None)` is
//! `None`). `libuvch264src` then sees an unconstrained downstream — `width=[1,
//! 32767]` — and picks the camera's MAXIMUM mode. An operator who configured
//! 720p watched a 4K idle capture: the highest-bandwidth USB alt-setting, a
//! needless MPP decode, and a preview that did not represent what the stream
//! would send.
//!
//! This store is the engine's memory of the geometry the operator actually
//! configured. It is written at the ONE place that geometry is resolved and
//! validated — `resolve_session_encode`, inside `build_session` — so there is no
//! second fallible resolve to swallow, and both `start` and `change-config` feed
//! it for free.
//!
//! # Why this one IS persisted (and `KnownGood` is not)
//!
//! [`super::change_policy::KnownGood`] deliberately does NOT survive a restart: a
//! rollback target must have proven itself on THIS boot, and restoring an
//! unverified config would be a second guess dressed up as a recovery. A preview
//! geometry is not a safety-critical target — it is a hint that decides which
//! camera mode a 640×360 preview asks for. Losing it on every boot means a
//! freshly booted device previews at camera maximum until the operator streams
//! once, which is exactly the defect this module exists to remove. So it is
//! written to the unit's `StateDirectory` and read back at construction.
//!
//! A failure to read or write is NEVER fatal and never silent: it degrades to the
//! in-memory value and says so on stderr (the journal).

use std::path::PathBuf;

use parking_lot::Mutex;

use cerastream_core::graph::{config_mapping, Overrides};
use cerastream_ipc::start_attempt::StartAttemptId;

/// Overridden by tests (and available as an escape hatch on a device whose unit
/// has no `StateDirectory`).
const STATE_DIR_ENV: &str = "CERASTREAM_STATE_DIR";
/// Set by systemd from `StateDirectory=cerastream`. Colon-separated when the unit
/// declares several; the engine only ever wants the first.
const SYSTEMD_STATE_DIR_ENV: &str = "STATE_DIRECTORY";
/// Where the state lives when the process was started outside systemd.
const DEFAULT_STATE_DIR: &str = "/var/lib/cerastream";
const STATE_FILE: &str = "capture-geometry.json";

/// The last capture geometry the engine resolved for a live session, retained
/// across stop and across restart so the idle preview follows the operator's
/// configuration instead of the camera's maximum mode.
pub(crate) struct CaptureGeometryStore {
    current: Mutex<Geometry>,
    persisted: Mutex<Overrides>,
    /// `None` disables persistence entirely (no writable state directory); the
    /// store still works, it just forgets on restart.
    path: Option<PathBuf>,
}

#[derive(Default)]
struct Geometry {
    value: Overrides,
    // Never persist the program lock as a camera mode.
    program: Option<(u32, u32)>,
    apply: Option<((StartAttemptId, String), Apply)>,
}

enum Apply {
    Pending,
    Applied(Box<Overrides>, Option<(u32, u32)>),
    Discarded,
}

impl CaptureGeometryStore {
    /// Build the store for the running process, seeding it from the persisted
    /// file when one is readable. Under `cfg(test)` it is always in-memory, so a
    /// unit test can never read or write the host's real state directory.
    pub(crate) fn for_process() -> Self {
        if cfg!(test) {
            return Self::in_memory();
        }
        Self::from_path(state_path())
    }

    fn from_path(path: Option<PathBuf>) -> Self {
        let current = path.as_ref().map(read_geometry).unwrap_or_default();
        Self {
            persisted: Mutex::new(current.clone()),
            current: Mutex::new(Geometry {
                value: current,
                program: None,
                apply: None,
            }),
            path,
        }
    }

    /// A store with no persistence, for tests and for an engine built without a
    /// state directory.
    pub(crate) fn in_memory() -> Self {
        Self::from_path(None)
    }

    /// The geometry the idle preview should constrain its capture to. An empty
    /// value means "nothing configured yet" and preserves device-driven mode
    /// selection.
    pub(crate) fn current(&self) -> Overrides {
        self.current.lock().value.clone()
    }

    /// Record the geometry resolved for a session build. Writing the file is
    /// skipped when nothing changed, so a reconnect storm does not hammer /var.
    #[cfg(test)]
    pub(crate) fn record(&self, resolved: &Overrides) {
        self.record_program(resolved, None);
    }

    pub(in crate::engine) fn snapshot(&self) -> (Overrides, Option<(u32, u32)>) {
        let current = self.current.lock();
        (current.value.clone(), current.program)
    }

    pub(in crate::engine) fn record_program(
        &self,
        resolved: &Overrides,
        program: Option<(u32, u32)>,
    ) {
        let mut current = self.current.lock();
        current.apply = None;
        current.program = program;
        current.value = geometry_only(resolved);
        drop(current);
        self.persist();
    }

    /// Register, apply and discard in sections ordered by Engine.inner. These
    /// methods update memory only; persistence never holds Engine.inner.
    pub(in crate::engine) fn register(&self, stream: StartAttemptId, id: String) {
        self.current.lock().apply = Some(((stream, id), Apply::Pending));
    }

    pub(in crate::engine) fn forget_undo(&self) {
        self.current.lock().apply = None;
    }

    pub(in crate::engine) fn apply(
        &self,
        resolved: &Overrides,
        intended: &cerastream_ipc::messages::StartParams,
    ) {
        let mut current = self.current.lock();
        let value = geometry_only(resolved);
        if let Some((_, Apply::Discarded)) = current.apply {
            return;
        }
        let previous = std::mem::replace(&mut current.value, value);
        let program = intended
            .locked_size
            .as_deref()
            .and_then(crate::engine::output_size::pixels);
        let old_program = std::mem::replace(&mut current.program, program);
        if let Some((_, state @ Apply::Pending)) = current.apply.as_mut() {
            *state = Apply::Applied(Box::new(previous), old_program);
        }
    }

    pub(in crate::engine) fn discard(&self, stream: &StartAttemptId, id: &str) -> bool {
        let mut current = self.current.lock();
        let Some(((owner, attempt), state)) = current.apply.as_mut() else {
            return false;
        };
        if owner != stream || attempt != id {
            return false;
        }
        match std::mem::replace(state, Apply::Discarded) {
            Apply::Applied(previous, program) => {
                current.value = *previous;
                current.program = program;
                true
            }
            Apply::Pending | Apply::Discarded => false,
        }
    }

    pub(in crate::engine) fn persist(&self) {
        if let Some(path) = &self.path {
            // Read the most recent value after taking the writer lane. A delayed
            // caller must not write its stale snapshot after a newer mutation.
            let mut persisted = self.persisted.lock();
            let snapshot = self.current();
            if *persisted != snapshot && write_geometry(path, &snapshot) {
                *persisted = snapshot;
            }
        }
    }
}

fn geometry_only(resolved: &Overrides) -> Overrides {
    Overrides {
        resolution: resolved.resolution,
        framerate: resolved.framerate,
        ..Default::default()
    }
}

/// The state file path, or `None` when no directory is configured — the engine
/// then keeps the geometry in memory only.
fn state_path() -> Option<PathBuf> {
    let dir = std::env::var(STATE_DIR_ENV)
        .ok()
        .or_else(|| {
            std::env::var(SYSTEMD_STATE_DIR_ENV)
                .ok()
                .and_then(|dirs| dirs.split(':').next().map(str::to_string))
        })
        .unwrap_or_else(|| DEFAULT_STATE_DIR.to_string());
    if dir.is_empty() {
        return None;
    }
    Some(PathBuf::from(dir).join(STATE_FILE))
}

/// Read the persisted geometry. A missing file is the normal first-boot case and
/// stays quiet; anything else is reported, because a geometry that silently fails
/// to load is precisely how this defect hid the first time.
fn read_geometry(path: &PathBuf) -> Overrides {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Overrides::default(),
        Err(e) => {
            cerastream_core::jlog!(
                Error,
                "idle-preview geometry: cannot read {}: {e}; using device default",
                path.display()
            );
            return Overrides::default();
        }
    };
    match parse_geometry(&raw) {
        Ok(geometry) => geometry,
        Err(reason) => {
            cerastream_core::jlog!(
                Error,
                "idle-preview geometry: ignoring {} ({reason}); using device default",
                path.display()
            );
            Overrides::default()
        }
    }
}

/// Parse the persisted document through the SAME wire vocabulary `StartParams`
/// uses, so a value the graph can no longer realize is rejected here rather than
/// resurfacing as an unbuildable pipeline.
fn parse_geometry(raw: &str) -> Result<Overrides, String> {
    let doc: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("malformed JSON: {e}"))?;
    let resolution = match doc.get("resolution").and_then(serde_json::Value::as_str) {
        Some(wire) => Some(
            config_mapping::resolution_from_wire(wire).map_err(|e| format!("resolution: {e}"))?,
        ),
        None => None,
    };
    let framerate = match doc.get("framerate").and_then(serde_json::Value::as_f64) {
        Some(fps) => {
            Some(config_mapping::framerate_from_wire(fps).map_err(|e| format!("framerate: {e}"))?)
        }
        None => None,
    };
    Ok(Overrides {
        resolution,
        framerate,
        ..Default::default()
    })
}

/// A journal-readable rendering of the geometry an idle preview applied, so a
/// device that previews at the wrong mode says why in one line instead of needing
/// a `GST_DEBUG` capture to tell "nothing configured" from "configured and lost".
pub(crate) fn describe_geometry(geometry: &Overrides) -> String {
    let Some(resolution) = geometry.resolution else {
        return match geometry.framerate {
            Some(fps) => format!("device default @{}", config_mapping::framerate_to_wire(fps)),
            None => "device default (none configured yet)".to_string(),
        };
    };
    match geometry.framerate {
        Some(fps) => format!(
            "{}@{}",
            config_mapping::resolution_to_wire(resolution),
            config_mapping::framerate_to_wire(fps)
        ),
        None => format!(
            "{} @device default",
            config_mapping::resolution_to_wire(resolution)
        ),
    }
}

/// Rename a completed sibling file so readers never see a partial write.
/// This preview hint is best effort, not durable across power loss.
fn write_geometry(path: &PathBuf, geometry: &Overrides) -> bool {
    let doc = serde_json::json!({
        "resolution": geometry.resolution.map(config_mapping::resolution_to_wire),
        "framerate": geometry.framerate.map(config_mapping::framerate_to_wire),
    });
    let tmp = path.with_extension("json.tmp");
    let written =
        std::fs::write(&tmp, format!("{doc}\n")).and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        cerastream_core::jlog!(
            Error,
            "idle-preview geometry: cannot persist to {}: {e}; keeping it in memory only",
            path.display()
        );
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use cerastream_core::graph::{Framerate, Resolution};

    impl super::super::SharedPreviewLeg {
        pub(in crate::engine) fn use_geometry_file(&mut self, path: PathBuf) {
            self.geometry = Arc::new(CaptureGeometryStore::from_path(Some(path)));
        }
    }

    fn configured() -> Overrides {
        Overrides {
            resolution: Some(Resolution::P720),
            framerate: Some(Framerate::F30),
            ..Default::default()
        }
    }

    #[test]
    fn persist_regression_identical_start_retries_failed_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        let tmp = path.with_extension("json.tmp");
        let mut leg = super::super::SharedPreviewLeg::new();
        leg.use_geometry_file(path.clone());
        let store = leg.capture_geometry();
        std::fs::create_dir(&tmp).unwrap();
        store.record(&configured());
        assert_eq!(store.current(), configured());
        assert!(!path.exists());
        std::fs::remove_dir(tmp).unwrap();
        store.record(&configured());
        leg.use_geometry_file(path);
        assert_eq!(leg.capture_geometry().current(), configured());
    }

    #[test]
    fn persisted_geometry_round_trips_through_the_wire_vocabulary() {
        let dir = tempdir();
        let path = dir.join(STATE_FILE);
        write_geometry(&path, &configured());
        assert_eq!(read_geometry(&path), configured());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn absent_state_file_is_the_quiet_first_boot_case() {
        let dir = tempdir();
        assert_eq!(read_geometry(&dir.join(STATE_FILE)), Overrides::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unrealizable_persisted_values_degrade_to_the_device_default() {
        assert!(parse_geometry("{ not json").is_err());
        assert!(parse_geometry(r#"{"resolution":"1234x567"}"#).is_err());
        assert!(parse_geometry(r#"{"framerate":13.0}"#).is_err());
        // A document carrying neither key is valid and means "nothing configured".
        assert_eq!(
            parse_geometry("{}").expect("empty doc"),
            Overrides::default()
        );
    }

    #[test]
    fn record_keeps_only_the_capture_geometry_fields() {
        let store = CaptureGeometryStore::in_memory();
        store.record(&Overrides {
            resolution: Some(Resolution::P720),
            framerate: Some(Framerate::F30),
            audio_device: Some("hw:1".to_string()),
            bitrate_overlay: Some(true),
            ..Default::default()
        });
        assert_eq!(store.current(), configured());
    }

    /// A process-unique scratch directory; `cargo` gives every test binary its own
    /// `TMPDIR` entry, so no cleanup race between tests.
    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cerastream-geometry-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch state dir");
        dir
    }
}
