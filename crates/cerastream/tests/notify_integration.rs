//! Integration test for the supervised `run` loop's sd_notify surface.
//!
//! Drives the real `cerastream run` binary against a fake `$NOTIFY_SOCKET`
//! (an `AF_UNIX` `SOCK_DGRAM` we bind here) and asserts the systemd `Type=notify`
//! contract without needing systemd: `READY=1` on start, `WATCHDOG=1` while frames
//! advance, `STOPPING=1` on `SIGTERM`, and a clean exit code 0. A second scenario
//! engages the stall hook and asserts the watchdog ping is *withheld* (the
//! boot-parity CHECK 3 zombie-encode gate), observable both as the absence of
//! `WATCHDOG=1` datagrams and as the withhold reason in the engine's logs.

use std::io::Read;
use std::os::unix::net::UnixDatagram;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_cerastream");

/// Bind a private datagram socket and hand back (socket, path) to use as
/// `$NOTIFY_SOCKET`.
fn notify_socket(tag: &str) -> (UnixDatagram, String) {
    let path = format!(
        "{}/cerastream-notify-{}-{}.sock",
        std::env::temp_dir().display(),
        tag,
        std::process::id()
    );
    let _ = std::fs::remove_file(&path);
    let sock = UnixDatagram::bind(&path).expect("bind notify socket");
    sock.set_read_timeout(Some(Duration::from_secs(4)))
        .expect("set read timeout");
    (sock, path)
}

/// Receive one datagram as a string, or `None` on timeout.
fn recv(sock: &UnixDatagram) -> Option<String> {
    let mut buf = [0u8; 256];
    match sock.recv(&mut buf) {
        Ok(n) => Some(String::from_utf8_lossy(&buf[..n]).into_owned()),
        Err(_) => None,
    }
}

/// Read datagrams until one contains `needle` or `budget` elapses.
fn wait_for(sock: &UnixDatagram, needle: &str, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        match recv(sock) {
            Some(msg) if msg.contains(needle) => return true,
            Some(_) => continue,
            None => return false,
        }
    }
    false
}

fn spawn_run(notify_path: &str, extra_env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(BIN);
    cmd.arg("run")
        .env("NOTIFY_SOCKET", notify_path)
        // Fast cadence so the test does not wait the 30 s production default.
        .env("CERASTREAM_WATCHDOG_PING_MS", "100")
        .env("CERASTREAM_RUN_TICK_MS", "50")
        .env("CERASTREAM_READY_DELAY_MS", "0")
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn cerastream run")
}

fn sigterm(child: &Child) {
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(status.success(), "kill -TERM failed");
}

fn drain_stderr(child: &mut Child) -> String {
    let mut s = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut s);
    }
    s
}

#[test]
fn healthy_run_notifies_ready_watchdog_then_clean_stop() {
    let (sock, path) = notify_socket("healthy");
    let mut child = spawn_run(&path, &[]);

    assert!(
        wait_for(&sock, "READY=1", Duration::from_secs(4)),
        "expected READY=1 on start"
    );
    assert!(
        wait_for(&sock, "WATCHDOG=1", Duration::from_secs(4)),
        "expected WATCHDOG=1 while frames advance"
    );

    sigterm(&child);
    assert!(
        wait_for(&sock, "STOPPING=1", Duration::from_secs(4)),
        "expected STOPPING=1 on SIGTERM"
    );

    let status = child.wait().expect("wait for child");
    assert_eq!(status.code(), Some(0), "clean shutdown must exit 0");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn injected_stall_withholds_watchdog_ping() {
    let (sock, path) = notify_socket("stall");
    let mut child = spawn_run(&path, &[("CERASTREAM_DEBUG_STALL", "1")]);

    // Readiness is independent of frame liveness, so READY still fires.
    assert!(
        wait_for(&sock, "READY=1", Duration::from_secs(4)),
        "expected READY=1 even under injected stall"
    );

    // With the stall engaged the ping is withheld: no WATCHDOG=1 should arrive
    // across several ping intervals (cadence is 100 ms).
    assert!(
        !wait_for(&sock, "WATCHDOG=1", Duration::from_millis(600)),
        "WATCHDOG=1 must be withheld while the stall hook is engaged"
    );

    sigterm(&child);
    assert!(
        wait_for(&sock, "STOPPING=1", Duration::from_secs(4)),
        "expected STOPPING=1 on SIGTERM"
    );

    let status = child.wait().expect("wait for child");
    assert_eq!(status.code(), Some(0), "clean shutdown must exit 0");

    let logs = drain_stderr(&mut child);
    assert!(
        logs.contains("WATCHDOG withheld: stall-injected"),
        "withhold reason must be observable in logs; got:\n{logs}"
    );

    let _ = std::fs::remove_file(&path);
}
