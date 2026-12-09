use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::process::{pidfd_open, Pid, PidfdFlags};

use super::*;
use crate::engine::start_attempt::LegacyStream;

const PROBE_ROOT: &str = "CERASTREAM_CHECKPOINT_PROBE_ROOT";
const ORIGINAL_PANIC: &str = "control response: Elapsed(())";
const WRITER_ENTERED: &str = "checkpoint fixture writer is parked";

#[derive(Clone, Copy)]
enum Fault {
    RecordLock,
    WriterStall,
    FileError,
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
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(PROBE_ROOT, output)
        .env("TMPDIR", root.path())
        .env("RUST_BACKTRACE", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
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
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(
        exited,
        Ok(true),
        "fixture did not exit within its bound:\n{stderr}"
    );
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(stderr.contains(ORIGINAL_PANIC), "{stderr}");
    stderr
}

fn run_fault(root: PathBuf, fault: Fault) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (engine, _server, mut peer) = runtime.block_on(async {
        gstreamer::init().unwrap();
        let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
        let server = Server::new(Arc::clone(&engine));
        let mut peer = Peer::connect(&server).await;
        peer.checkpoint = Some(camera_swap_checkpoint::Checkpoint::new(
            Arc::clone(&engine),
            json!(NEVER_SEEN),
        ));
        start_observing(&mut peer).await;
        peer.checkpoint.as_mut().unwrap().arm_at(root, move || {
            if matches!(fault, Fault::WriterStall) {
                park_writer();
            }
        });
        tokio::time::pause();
        (engine, server, peer)
    });
    // No reaper here: only the diagnostic should try to inspect the held record.
    let mut wait = || {
        runtime.block_on(peer.next());
    };
    match fault {
        Fault::RecordLock => {
            let legacy = LegacyStream::new().unwrap();
            let record = Arc::clone(&legacy.record);
            engine.inner.lock().legacy_stream = Some(legacy);
            record.with_state_held_for_test(|| {
                eprintln!("checkpoint fixture holds the Stop record");
                wait();
            });
        }
        Fault::WriterStall | Fault::FileError => wait(),
    }
}

fn park_writer() {
    eprintln!("{WRITER_ENTERED}");
    let (_never_send, parked) = mpsc::channel::<()>();
    let _closed = parked.recv();
}

#[tokio::test]
async fn missing_last_end_retains_checkpoint_after_the_peer_timeout_panics() {
    gstreamer::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let server = Server::new(Arc::clone(&engine));
    let root = tempfile::tempdir().unwrap();
    let stream = json!(NEVER_SEEN);
    let mut peer = Peer::connect(&server).await;
    peer.checkpoint = Some(camera_swap_checkpoint::Checkpoint::new(
        Arc::clone(&engine),
        stream.clone(),
    ));
    start_observing(&mut peer).await;
    peer.checkpoint
        .as_mut()
        .unwrap()
        .arm_at(root.path().to_path_buf(), || {});

    // A live socket and its real authority snapshot, but no stream to publish an end.
    tokio::time::pause();
    let failure = tokio::spawn(async move {
        until_reaping(&engine, &mut peer, |frame| {
            frame["last_end"]["stream_id"] == stream
        })
        .await
    })
    .await
    .unwrap_err()
    .into_panic();
    assert!(failure
        .downcast_ref::<String>()
        .is_some_and(|text| text.starts_with("control response")));

    let dirs: Vec<_> = fs::read_dir(root.path()).unwrap().collect();
    assert_eq!(dirs.len(), 1);
    let path = dirs.into_iter().next().unwrap().unwrap().path();
    let report: Value =
        serde_json::from_slice(&fs::read(path.join("last-end.json")).unwrap()).unwrap();
    assert!(!path.join("last-end.partial").exists());
    assert_eq!(report["deadline"], "control response");
    assert_eq!(report["engine"]["state"], "idle");
    assert_eq!(report["engine"]["retirement_pending"], false);
    assert_eq!(report["events_kept"], 1);
    assert_eq!(report["events"][0]["snapshot"], true);
    assert_eq!(report["events"][0]["state"], "idle");
    assert!(report["events"][0]["elapsed_us"].as_u64() < report["elapsed_us"].as_u64());
}
