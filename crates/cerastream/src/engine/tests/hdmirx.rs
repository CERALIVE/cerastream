//! `hdmirx.setEdidProfile` — the transaction, both refusal mechanisms, the
//! restore-on-verify-failure path, and the fail-soft persisted config.
//!
//! Every hardware touch goes through a fake [`EdidWriter`]; the only real I/O is
//! the temp-file + rename persistence, which is the thing under test.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cerastream_core::config::Config;
use cerastream_core::sources::{DvMode, DvProbe};
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{EdidProfile, EdidSettleOutcome, SetEdidProfileParams, StreamState};
use parking_lot::Mutex;

use crate::engine::hdmirx::config::{self, EDID_CONFIG_MAX_BYTES, EDID_PROFILE_KEY};
use crate::engine::hdmirx::writer::{profile_blob, EdidError, EdidWriter};
use crate::engine::Engine;

/// What the fake receiver does when asked to write or read back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FakeBehavior {
    /// A working receiver: the read-back returns exactly what was written.
    Honest,
    /// The driver's vb2 queue is streaming, so `VIDIOC_S_EDID` answers `-EBUSY`.
    WriteBusy,
    /// The write is accepted but the receiver reports different bytes.
    CorruptReadBack,
    RestoreBusy,
}

struct FakeEdidWriter {
    behavior: FakeBehavior,
    writes: Mutex<Vec<EdidProfile>>,
}

impl FakeEdidWriter {
    fn new(behavior: FakeBehavior) -> Self {
        Self {
            behavior,
            writes: Mutex::new(Vec::new()),
        }
    }

    fn writes(&self) -> Vec<EdidProfile> {
        self.writes.lock().clone()
    }
}

impl EdidWriter for FakeEdidWriter {
    fn write(&self, profile: EdidProfile) -> Result<(), EdidError> {
        if self.behavior == FakeBehavior::WriteBusy {
            return Err(EdidError::Busy);
        }
        let mut writes = self.writes.lock();
        writes.push(profile);
        if self.behavior == FakeBehavior::RestoreBusy && writes.len() == 2 {
            return Err(EdidError::Busy);
        }
        Ok(())
    }

    fn read_back(&self) -> Result<Vec<u8>, EdidError> {
        let last = *self
            .writes
            .lock()
            .last()
            .ok_or_else(|| EdidError::Io("nothing has been written".to_string()))?;
        if matches!(
            self.behavior,
            FakeBehavior::CorruptReadBack | FakeBehavior::RestoreBusy
        ) {
            let mut bytes = profile_blob(last);
            bytes[64] ^= 0xFF;
            return Ok(bytes);
        }
        Ok(profile_blob(last))
    }
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cerastream-hdmirx-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn seed_config(path: &Path, profile: EdidProfile) {
    config::write_profile(path, profile).expect("seed persisted profile");
}

fn idle_engine() -> Engine {
    Engine::new(Config::default(), HardwareKind::Generic)
}

fn locked_probe(_path: &str) -> DvProbe {
    DvProbe::Locked(DvMode {
        width: 3840,
        height: 2160,
        framerate: "60/1".to_string(),
    })
}

fn no_signal_probe(_path: &str) -> DvProbe {
    DvProbe::NoSignal
}

async fn apply(
    engine: &Engine,
    writer: &FakeEdidWriter,
    config_path: &Path,
    profile: EdidProfile,
    probe: &(dyn Fn(&str) -> DvProbe + Sync),
) -> Result<cerastream_ipc::messages::SetEdidProfileResult, EngineError> {
    engine
        .set_edid_profile_with(
            SetEdidProfileParams { profile },
            writer,
            config_path,
            probe,
            Duration::from_millis(20),
        )
        .await
}

#[tokio::test]
async fn an_idle_switch_to_robust_4k60_writes_verifies_and_persists() {
    let dir = scratch_dir("switch-to-robust");
    let path = dir.join("hdmirx.conf");
    seed_config(&path, EdidProfile::Full);
    let engine = idle_engine();
    let writer = FakeEdidWriter::new(FakeBehavior::Honest);

    let result = apply(
        &engine,
        &writer,
        &path,
        EdidProfile::Robust4k60,
        &locked_probe,
    )
    .await
    .expect("idle switch is accepted");

    assert_eq!(result.profile, EdidProfile::Robust4k60);
    assert_eq!(result.previous, EdidProfile::Full);
    assert!(result.applied);
    assert_eq!(writer.writes(), vec![EdidProfile::Robust4k60]);
    assert_eq!(config::read_profile(&path), EdidProfile::Robust4k60);
    let persisted = std::fs::read_to_string(&path).expect("persisted document");
    assert!(
        persisted.contains(&format!("{EDID_PROFILE_KEY} = robust-4k60")),
        "unexpected persisted document: {persisted}"
    );
}

#[tokio::test]
async fn an_idle_switch_back_to_full_writes_verifies_and_persists() {
    let dir = scratch_dir("switch-to-full");
    let path = dir.join("hdmirx.conf");
    seed_config(&path, EdidProfile::Robust4k60);
    let engine = idle_engine();
    let writer = FakeEdidWriter::new(FakeBehavior::Honest);

    let result = apply(&engine, &writer, &path, EdidProfile::Full, &locked_probe)
        .await
        .expect("idle switch is accepted");

    assert_eq!(result.profile, EdidProfile::Full);
    assert_eq!(result.previous, EdidProfile::Robust4k60);
    assert_eq!(writer.writes(), vec![EdidProfile::Full]);
    assert_eq!(config::read_profile(&path), EdidProfile::Full);
}

/// Refusal mechanism ONE: the engine's own liveness pre-check. The writer is
/// honest, so only the pre-check can stop this — and it must stop it before any
/// hardware call at all.
#[tokio::test]
async fn a_live_capture_leg_refuses_the_switch_at_the_precheck() {
    let dir = scratch_dir("precheck-refusal");
    let path = dir.join("hdmirx.conf");
    seed_config(&path, EdidProfile::Full);
    let engine = idle_engine();
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Streaming;
    }
    let writer = FakeEdidWriter::new(FakeBehavior::Honest);

    let error = apply(
        &engine,
        &writer,
        &path,
        EdidProfile::Robust4k60,
        &locked_probe,
    )
    .await
    .expect_err("a live capture leg refuses the switch");

    assert_capture_active(&error);
    assert!(
        writer.writes().is_empty(),
        "the pre-check must refuse before any hardware write"
    );
    assert_eq!(config::read_profile(&path), EdidProfile::Full);
}

/// Refusal mechanism TWO: the driver's own `-EBUSY` guard, reached with the
/// engine IDLE so the pre-check cannot be what refuses. Both mechanisms answer
/// in the same typed class, and neither leaks an errno.
#[tokio::test]
async fn a_kernel_busy_write_maps_to_the_same_capture_active_refusal() {
    let dir = scratch_dir("kernel-busy-refusal");
    let path = dir.join("hdmirx.conf");
    seed_config(&path, EdidProfile::Full);
    let engine = idle_engine();
    assert!(
        !engine.capture_active(),
        "this test must reach the kernel guard, not the pre-check"
    );
    let writer = FakeEdidWriter::new(FakeBehavior::WriteBusy);

    let error = apply(
        &engine,
        &writer,
        &path,
        EdidProfile::Robust4k60,
        &locked_probe,
    )
    .await
    .expect_err("the driver's EBUSY guard refuses the switch");

    assert_capture_active(&error);
    assert_eq!(config::read_profile(&path), EdidProfile::Full);
}

fn assert_capture_active(error: &EngineError) {
    let EngineError::ParamsInvalid(message) = error else {
        panic!("expected a ParamsInvalid-class refusal, got {error:?}");
    };
    assert!(
        message.starts_with("capture-active:"),
        "unexpected refusal: {message}"
    );
    for leaked in ["EBUSY", "errno", "Os {", "-16"] {
        assert!(
            !message.contains(leaked),
            "raw ioctl detail {leaked:?} leaked to the caller: {message}"
        );
    }
}

#[tokio::test]
async fn a_failed_byte_verify_restores_the_previous_profile_and_persists_nothing() {
    let dir = scratch_dir("verify-failure");
    let path = dir.join("hdmirx.conf");
    seed_config(&path, EdidProfile::Full);
    let before = std::fs::read(&path).expect("seeded document");
    let engine = idle_engine();
    let writer = FakeEdidWriter::new(FakeBehavior::CorruptReadBack);

    let error = apply(
        &engine,
        &writer,
        &path,
        EdidProfile::Robust4k60,
        &locked_probe,
    )
    .await
    .expect_err("a mismatched read-back fails the transaction");

    let EngineError::Internal(message) = &error else {
        panic!("expected an Internal-class failure, got {error:?}");
    };
    assert!(
        message.starts_with("edid-verify-failed:"),
        "unexpected failure: {message}"
    );
    assert_eq!(
        writer.writes(),
        vec![EdidProfile::Robust4k60, EdidProfile::Full],
        "the previous profile must be written back"
    );
    assert_eq!(
        std::fs::read(&path).expect("document survives"),
        before,
        "the persisted choice must be byte-unchanged"
    );
    assert_eq!(config::read_profile(&path), EdidProfile::Full);
    assert!(
        !path.with_extension("conf.tmp").exists(),
        "no temp file may survive a failed transaction"
    );
}

#[test]
fn persist_regression_restore_reports_the_second_write() {
    let path = scratch_dir("restore-outcome").join("hdmirx.conf");
    seed_config(&path, EdidProfile::Full);
    for (behavior, outcome) in [
        (
            FakeBehavior::RestoreBusy,
            "restore write failed; active profile unknown",
        ),
        (
            FakeBehavior::CorruptReadBack,
            "restore write accepted; not verified",
        ),
    ] {
        let writer = FakeEdidWriter::new(behavior);
        let error = crate::engine::hdmirx::EdidTransaction {
            writer: &writer,
            config_path: &path,
        }
        .apply(EdidProfile::Robust4k60, false)
        .unwrap_err();
        let EngineError::Internal(message) = error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(
            writer.writes(),
            [EdidProfile::Robust4k60, EdidProfile::Full]
        );
        assert!(message.starts_with("edid-verify-failed:"));
        assert!(message.contains(outcome), "{message}");
        assert_eq!(config::read_profile(&path), EdidProfile::Full);
    }
}

#[tokio::test]
async fn a_corrupt_oversized_or_absent_config_degrades_to_full() {
    let dir = scratch_dir("config-degrade");

    let absent = dir.join("absent.conf");
    assert_eq!(config::read_profile(&absent), EdidProfile::Full);

    let corrupt = dir.join("corrupt.conf");
    std::fs::write(&corrupt, "\u{0}\u{1}not a config at all\n").expect("write corrupt");
    assert_eq!(config::read_profile(&corrupt), EdidProfile::Full);

    let unknown_value = dir.join("unknown.conf");
    std::fs::write(&unknown_value, format!("{EDID_PROFILE_KEY} = wat\n")).expect("write unknown");
    assert_eq!(config::read_profile(&unknown_value), EdidProfile::Full);

    let oversized = dir.join("oversized.conf");
    let mut padding = format!("{EDID_PROFILE_KEY} = robust-4k60\n");
    padding.push_str(&"# padding\n".repeat(
        (usize::try_from(EDID_CONFIG_MAX_BYTES).expect("cap fits in usize") / "# padding\n".len())
            + 2,
    ));
    std::fs::write(&oversized, padding).expect("write oversized");
    assert!(
        std::fs::metadata(&oversized)
            .expect("oversized metadata")
            .len()
            > EDID_CONFIG_MAX_BYTES
    );
    assert_eq!(config::read_profile(&oversized), EdidProfile::Full);

    let directory = dir.join("a-directory.conf");
    std::fs::create_dir_all(&directory).expect("directory in place of a file");
    assert_eq!(config::read_profile(&directory), EdidProfile::Full);
}

#[test]
fn the_parser_tolerates_comments_quotes_whitespace_and_takes_the_last_assignment() {
    assert_eq!(
        config::parse_profile("# a comment\n\n   hdmirx.edid_profile   =   \"robust-4k60\"   \n"),
        Some(EdidProfile::Robust4k60)
    );
    assert_eq!(
        config::parse_profile("hdmirx.edid_profile = full\nhdmirx.edid_profile = 'robust-4k60'\n"),
        Some(EdidProfile::Robust4k60)
    );
    assert_eq!(
        config::parse_profile("# hdmirx.edid_profile = robust-4k60\n"),
        None
    );
    assert_eq!(config::parse_profile("other.key = robust-4k60\n"), None);
}

#[test]
fn the_two_profiles_write_different_checksummed_blobs() {
    let full = profile_blob(EdidProfile::Full);
    let robust = profile_blob(EdidProfile::Robust4k60);
    assert_ne!(full, robust);
    for blob in [&full, &robust] {
        assert_eq!(blob[..8], [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        for block in blob.chunks(128) {
            assert_eq!(
                block.iter().fold(0_u8, |acc, byte| acc.wrapping_add(*byte)),
                0,
                "each EDID block must sum to zero mod 256"
            );
        }
    }
}

#[tokio::test]
async fn the_settle_wait_reports_no_signal_once_the_bound_elapses() {
    let outcome = crate::engine::hdmirx::settle(
        Some("/dev/hdmirx"),
        &no_signal_probe,
        Duration::from_millis(20),
    )
    .await;
    assert_eq!(outcome, EdidSettleOutcome::NoSignal);

    let relocked = crate::engine::hdmirx::settle(
        Some("/dev/hdmirx"),
        &locked_probe,
        Duration::from_millis(20),
    )
    .await;
    assert_eq!(relocked, EdidSettleOutcome::Relocked);

    let no_receiver =
        crate::engine::hdmirx::settle(None, &no_signal_probe, Duration::from_millis(20)).await;
    assert_eq!(no_receiver, EdidSettleOutcome::Unknown);
}
