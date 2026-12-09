use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::process::{pidfd_open, Pid, PidfdFlags};

use super::*;
use crate::engine::start_attempt::LegacyStream;
use camera_swap_checkpoint::{Checkpoint, Mailbox, ReportStage};

#[path = "camera_swap_checkpoint_file_fixture.rs"]
mod file_fixture;

const PROBE_ROOT: &str = "CERASTREAM_CHECKPOINT_PROBE_ROOT";
const ORIGINAL_PANIC: &str = "control response: Elapsed(())";
const WRITER_ENTERED: &str = "checkpoint fixture writer is parked";
const UNLOCK_STALLED: &str = "checkpoint fixture queued one waiter and stalled guard release";
const UNWOUND: &str = "checkpoint fixture observed the original unwind";
const NO_ACK: &str = "checkpoint fixture withheld completion after the write";

#[derive(Clone, Copy)]
enum Fault {
    RecordLock,
    WriterStall,
    FileError,
    GuardRelease,
    Acknowledgement,
    Capture,
}

#[test]
fn held_stop_record_cannot_hide_the_original_timeout() {
    let stderr = check_fault(
        concat!(
            module_path!(),
            "::held_stop_record_cannot_hide_the_original_timeout"
        ),
        Fault::RecordLock,
    );
    assert!(
        stderr.contains("camera-swap last_end checkpoint "),
        "{stderr}"
    );
}

#[test]
fn a_writer_that_never_returns_cannot_hide_the_original_timeout() {
    let stderr = check_fault(
        concat!(
            module_path!(),
            "::a_writer_that_never_returns_cannot_hide_the_original_timeout"
        ),
        Fault::WriterStall,
    );
    assert_panic_precedes(&stderr, WRITER_ENTERED);
}

#[test]
fn a_failed_file_write_is_reported_after_the_original_timeout() {
    let stderr = check_fault(
        concat!(
            module_path!(),
            "::a_failed_file_write_is_reported_after_the_original_timeout"
        ),
        Fault::FileError,
    );
    assert_panic_precedes(&stderr, "checkpoint write failed:");
}

#[test]
fn an_engine_waiter_cannot_delay_the_original_timeout() {
    let stderr = check_fault(
        concat!(
            module_path!(),
            "::an_engine_waiter_cannot_delay_the_original_timeout"
        ),
        Fault::GuardRelease,
    );
    assert_panic_precedes(&stderr, UNLOCK_STALLED);
}

#[test]
fn libtest_capture_keeps_the_panic_first_visible() {
    let output = check_fault(
        concat!(
            module_path!(),
            "::libtest_capture_keeps_the_panic_first_visible"
        ),
        Fault::Capture,
    );
    assert!(
        !output.contains("camera-swap last_end checkpoint "),
        "{output}"
    );
}

#[test]
fn a_missing_report_acknowledgement_cannot_delay_unwind() {
    let stderr = check_fault(
        concat!(
            module_path!(),
            "::a_missing_report_acknowledgement_cannot_delay_unwind"
        ),
        Fault::Acknowledgement,
    );
    assert_panic_precedes(&stderr, NO_ACK);
}

fn assert_panic_precedes(stderr: &str, diagnostic: &str) {
    let original = stderr.find(ORIGINAL_PANIC).unwrap();
    let extra = stderr
        .find(diagnostic)
        .unwrap_or_else(|| panic!("{stderr}"));
    assert!(
        original < extra,
        "diagnostic preceded the original panic:\n{stderr}"
    );
}

fn check_fault(test: &str, fault: Fault) -> String {
    if let Some(root) = std::env::var_os(PROBE_ROOT) {
        run_fault(PathBuf::from(root), fault);
        panic!("the fixture did not time out");
    }

    // A real test subprocess makes the default panic hook and process exit observable
    // without changing global hooks or leaking an intentionally blocked thread.
    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("checkpoints");
    if matches!(fault, Fault::FileError) {
        fs::write(&output, "not a directory").unwrap();
    }
    let (_, test) = test.split_once("::").unwrap();
    // A regular file cannot fill up like an undrained pipe while we wait on the pidfd.
    let transcript = root.path().join("child.log");
    let log = fs::File::create(&transcript).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test])
        .env_remove("RUST_TEST_NOCAPTURE");
    if !matches!(fault, Fault::Capture) {
        command.arg("--nocapture");
    }
    let mut child = command
        .env(PROBE_ROOT, &output)
        .env("TMPDIR", root.path())
        .env("RUST_BACKTRACE", "0")
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    let exited = pidfd_open(Pid::from_child(&child), PidfdFlags::empty()).and_then(|fd| {
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let budget = Timespec::try_from(Duration::from_secs(2)).unwrap();
        poll(&mut fds, Some(&budget)).map(|ready| ready > 0)
    });
    if exited != Ok(true) {
        child.kill().unwrap();
    }
    let status = child.wait().unwrap();
    let stderr = fs::read_to_string(transcript).unwrap();
    assert_eq!(
        exited,
        Ok(true),
        "fixture did not exit within its bound:\n{stderr}"
    );
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(stderr.contains(ORIGINAL_PANIC), "{stderr}");
    assert!(stderr.contains(UNWOUND), "{stderr}");
    if matches!(fault, Fault::Capture | Fault::Acknowledgement) {
        assert!(report_path(&output).is_file());
    }
    stderr
}

fn run_fault(root: PathBuf, fault: Fault) {
    static MAILBOX: Mailbox = Mailbox::new();
    let cond = Arc::new(parking_lot::Condvar::new());
    let release = Arc::clone(&cond);
    let (progress, reported) = mpsc::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (engine, _server, mut peer) = runtime.block_on(async {
        gstreamer::init().unwrap();
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        let server = Server::new(Arc::clone(&engine));
        let mut peer = Peer::connect(&server).await;
        peer.checkpoint = Some(Checkpoint::new(json!(NEVER_SEEN)));
        start_observing(&mut peer).await;
        let checkpoint = peer.checkpoint.as_mut().unwrap();
        checkpoint.prepare_at(
            &MAILBOX,
            Arc::clone(&engine),
            root,
            move |stage| match stage {
                ReportStage::BeforeEngineUnlock if matches!(fault, Fault::GuardRelease) => {
                    // notify_all requeues the waiter onto the mutex, still locked by the sampler.
                    assert_eq!(release.notify_all(), 1);
                    eprintln!("{UNLOCK_STALLED}");
                    progress.send(()).unwrap();
                    park_forever();
                }
                ReportStage::BeforeFileWrite if matches!(fault, Fault::WriterStall) => {
                    eprintln!("{WRITER_ENTERED}");
                    progress.send(()).unwrap();
                    park_forever();
                }
                ReportStage::Finished if matches!(fault, Fault::Acknowledgement) => {
                    eprintln!("{NO_ACK}");
                    progress.send(()).unwrap();
                    park_forever();
                }
                ReportStage::Finished => progress.send(()).unwrap(),
                ReportStage::BeforeEngineUnlock | ReportStage::BeforeFileWrite => {}
            },
        );
        checkpoint.arm();
        tokio::time::pause();
        (engine, server, peer)
    });
    // No reaper here: only the diagnostic should try to inspect the held record.
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match fault {
        Fault::RecordLock => {
            let legacy = LegacyStream::new().unwrap();
            let record = Arc::clone(&legacy.record);
            engine.inner.lock().legacy_stream = Some(legacy);
            record.with_state_held_for_test(|| {
                eprintln!("checkpoint fixture holds the Stop record");
                runtime.block_on(peer.next());
            });
        }
        Fault::GuardRelease => {
            queue_condvar_waiter(&engine, cond);
            runtime.block_on(peer.next());
        }
        Fault::WriterStall | Fault::FileError | Fault::Acknowledgement | Fault::Capture => {
            runtime.block_on(peer.next());
        }
    }))
    .unwrap_err();
    eprintln!("{UNWOUND}");
    // Only the probe observes reporter progress, after the actual timeout has unwound.
    reported.recv_timeout(Duration::from_secs(1)).unwrap();
    std::panic::resume_unwind(failure);
}

fn queue_condvar_waiter(engine: &Arc<Engine>, cond: Arc<parking_lot::Condvar>) {
    let other = Arc::clone(engine);
    let (ready, locked) = mpsc::channel();
    std::thread::spawn(move || {
        let mut guard = other.inner.lock();
        ready.send(()).unwrap();
        cond.wait(&mut guard);
    });
    locked.recv().unwrap();
    // Acquiring after the notice fences the condvar's atomic unlock-and-enqueue.
    drop(engine.inner.lock());
}

fn park_forever() {
    let (_never_send, parked) = mpsc::channel::<()>();
    let _closed = parked.recv();
}

fn report_path(root: &std::path::Path) -> PathBuf {
    let mut dirs = fs::read_dir(root).unwrap();
    let path = dirs.next().unwrap().unwrap().path().join("last-end.json");
    assert!(dirs.next().is_none());
    path
}
