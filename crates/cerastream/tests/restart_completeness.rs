//! Restart-completeness (Task 41): a freshly-restarted engine must be *fully*
//! usable the instant it announces readiness — not merely bound.
//!
//! An orchestrator restoring device state after a restart has exactly one edge to
//! act on: systemd `READY=1`. Before this test's contract existed, `READY=1` was
//! sent as soon as the control socket was bound, while the device registry was
//! still filling in behind a 250 ms debounce. Measured on the RK3588 board
//! (3/3 runs): the unit went active at ~300 ms and `list-devices` stayed EMPTY for
//! a further ~340 ms. A restoration enumerating on that edge saw no hardware.
//!
//! The contract asserted here: the initial enumeration settles BEFORE `READY=1`,
//! and the device list observed at readiness is already the settled list.

#![cfg(target_os = "linux")]

#[path = "common/child.rs"]
mod child;
mod common;
// This integration binary and real_pipewire share the private session runner.
#[path = "real_pipewire/graph.rs"]
pub mod graph;
#[path = "restart_completeness/previous_stream.rs"]
mod previous_stream;
#[path = "real_pipewire/session.rs"]
pub mod session;
#[path = "restart_completeness/settlement.rs"]
mod settlement;

use std::env;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use child::OwnedChild;
use common::plugins::Plugins;
use common::*;
use rustix::process::Signal;
use serde_json::{json, Value};
use session::{Fixture, RESTART_SOURCE, WIREPLUMBER_CONFIG};

const FIXTURE_IDS: &[&str] = &[RESTART_SOURCE];
const READY_LOG_TIMEOUT: Duration = Duration::from_secs(5);
const RECEIVER_PLAYING_TIMEOUT: Duration = Duration::from_secs(10);
const READY_LOG: &str = "READY=1 (control plane up)";

fn with_graph(name: &str, tag: &str, body: impl FnOnce(&TestDir, &Plugins, &Path, &[&str])) {
    let fixture = Fixture::Restart;
    let installed = Plugins::installed_dir();
    let run = |private_runtime: Option<PathBuf>| {
        let dir = TestDir::new(tag);
        let plugins = Plugins::new(&dir, &installed);
        plugins.check_providers();
        if let Some(runtime) = private_runtime {
            body(&dir, &plugins, &runtime, FIXTURE_IDS);
        } else {
            let runtime = dir.join("runtime");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&runtime)
                .expect("create empty private PipeWire runtime");
            // Not `skip!`: CI has no PipeWire session manager, and everything but the
            // device comparison in `check_restart` still runs.
            eprintln!("RESTART_COMPLETENESS_EMPTY_GRAPH {name}: the engine sees no devices");
            body(&dir, &plugins, &runtime, &[]);
        }
    };
    if env::var("CERASTREAM_RUN_REAL_PIPEWIRE").as_deref() == Ok("required")
        && installed.join("libgstpipewire.so").is_file()
        && Fixture::restart_available(
            &env::var_os("PATH").unwrap_or_default(),
            Path::new(WIREPLUMBER_CONFIG),
        )
    {
        session::run(name, fixture, |_| {
            let runtime =
                PathBuf::from(env::var_os("PIPEWIRE_RUNTIME_DIR").expect("fixture runtime"));
            run(Some(runtime));
        });
    } else {
        run(None);
    }
}

fn spawn_isolated(
    dir: &TestDir,
    cfg: &Path,
    notify: &NotifySocket,
    plugins: &Plugins,
    runtime: &Path,
) -> (OwnedChild, Receiver<()>) {
    let mut command = engine_command(dir, cfg, Some(notify));
    plugins.env(&mut command);
    let (input, stderr) = UnixStream::pair().expect("engine stderr stream");
    let (ready, ready_log) = mpsc::channel();
    let mut log = OpenOptions::new()
        .append(true)
        .open(dir.join("engine.log"))
        .expect("open engine log for capture");
    std::thread::spawn(move || {
        for line in BufReader::new(input).lines() {
            let line = line.expect("read engine stderr");
            writeln!(log, "{line}").expect("capture engine stderr");
            if line.contains(READY_LOG) && ready.send(()).is_err() {
                // This boot doesn't inspect the order; continue draining logs.
            }
        }
    });
    let child = OwnedChild::spawn(
        "isolated cerastream",
        command
            .env("XDG_RUNTIME_DIR", runtime)
            .env("PIPEWIRE_RUNTIME_DIR", runtime)
            .env("PIPEWIRE_REMOTE", Fixture::Restart.remote())
            .stderr(Stdio::from(OwnedFd::from(stderr))),
    );
    (child, ready_log)
}

fn device_ids(reply: Value) -> Vec<String> {
    assert!(reply.get("error").is_none(), "list-devices failed: {reply}");
    let devices = reply["result"]["devices"]
        .as_array()
        .unwrap_or_else(|| panic!("list-devices did not return a devices array: {reply}"));
    let mut ids: Vec<String> = devices
        .iter()
        .map(|device| {
            device["input_id"]
                .as_str()
                .unwrap_or_else(|| panic!("list-devices input_id is missing: {device}"))
                .to_string()
        })
        .collect();
    ids.sort();
    ids
}

fn assert_ready_list(
    at_ready: &[String],
    after_settle: &[String],
    observed_within: Duration,
    log: impl FnOnce() -> String,
) {
    assert_eq!(
        at_ready,
        after_settle,
        "list-devices at READY was INCOMPLETE: saw {at_ready:?} at +{}ms, \
         but {after_settle:?} after the enumeration barrier\n{}",
        observed_within.as_millis(),
        log()
    );
}

#[test]
#[should_panic(expected = "list-devices at READY was INCOMPLETE")]
fn ready_comparison_rejects_different_lists() {
    assert_ready_list(
        &["first".to_string()],
        &["first".to_string(), "second".to_string()],
        Duration::ZERO,
        String::new,
    );
}

fn install_fixture_tool(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, "#!/bin/sh\nexit 0\n").expect("create placeholder tool");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .expect("make placeholder executable");
}

fn restart_fixture_prerequisites() -> (TestDir, PathBuf, PathBuf) {
    let dir = TestDir::new("restart-prerequisites");
    let path = dir.join("bin");
    std::fs::create_dir(&path).expect("create private tool path");
    let config = dir.join("wireplumber.conf");
    std::fs::write(&config, "").expect("create private policy config");
    for tool in [
        "pipewire",
        "wireplumber",
        "pw-dump",
        "inotifywait",
        "timeout",
    ] {
        install_fixture_tool(&path.join(tool));
    }
    (dir, path, config)
}

#[test]
fn restart_fixture_is_unavailable_without_pw_cli() {
    let (_dir, path, config) = restart_fixture_prerequisites();
    assert!(
        !Fixture::restart_available(path.as_os_str(), &config),
        "a PATH lacking pw-cli must select the empty graph"
    );
    install_fixture_tool(&path.join("pw-cli"));
    assert!(
        Fixture::restart_available(path.as_os_str(), &config),
        "the same PATH with pw-cli must admit the private fixture"
    );
}

#[test]
fn restart_fixture_requires_pw_cli_executable_by_the_runner() {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;

    let (_dir, path, config) = restart_fixture_prerequisites();
    let tool = path.join("pw-cli");
    install_fixture_tool(&tool);
    for mode in [0o644, 0o001] {
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(mode))
            .expect("set pw-cli execution permissions");
        let execution = Command::new("pw-cli").env("PATH", &path).status();
        eprintln!("pw-cli mode {mode:04o}: {execution:?}");
        // A privileged runner can execute the others-only case, but not 0644.
        let executable = match execution {
            Ok(status) => {
                assert_eq!(mode, 0o001, "pw-cli executed without any execute bit");
                assert!(status.success(), "pw-cli placeholder failed: {status}");
                true
            }
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::PermissionDenied, "mode {mode:04o}");
                false
            }
        };
        assert_eq!(
            Fixture::restart_available(path.as_os_str(), &config),
            executable,
            "pw-cli mode {mode:04o}: denied execution must select the empty graph"
        );
    }
}

/// An `sd_notify` datagram of exactly `total` bytes whose final field is `value`,
/// padded by a leading `STATUS` assignment.
fn padded_datagram(total: usize, value: &str, trailing_newline: bool) -> Vec<u8> {
    let pad = total - "STATUS=\n".len() - value.len() - usize::from(trailing_newline);
    let mut datagram = format!("STATUS={}\n{value}", "x".repeat(pad)).into_bytes();
    if trailing_newline {
        datagram.push(b'\n');
    }
    datagram
}

/// Datagram lengths bracketing the 256-byte point the receiver used to scan, plus
/// one far above it: at 257 the final newline is byte 257 after `READY=1` ends at 256.
const FIELD_END_LENGTHS: [usize; 5] = [255, 256, 257, 258, 1024];

fn assert_ready_datagram_ignored(packet: &[u8]) {
    use std::io::ErrorKind;
    use std::os::unix::net::UnixDatagram;

    let dir = TestDir::new("notify-field");
    let notify = NotifySocket::bind(&dir);
    let sender = UnixDatagram::unbound().expect("create sd_notify sender");
    sender
        .send_to(packet, &notify.path)
        .expect("send lookalike");
    // Queue the genuine event behind the lookalike so there is no timeout to wait out.
    sender
        .send_to(b"READY=1", &notify.path)
        .expect("send genuine READY");
    assert!(notify.wait_for("READY=1", Duration::from_secs(2)));
    notify
        .sock
        .set_nonblocking(true)
        .expect("inspect pending datagrams");
    assert!(
        matches!(notify.sock.recv(&mut [0; 8]), Err(error) if error.kind() == ErrorKind::WouldBlock),
        "returned before consuming the genuine READY=1; lookalike: {:?}",
        String::from_utf8_lossy(packet)
    );
}

#[test]
fn notify_does_not_accept_ready_with_a_different_value() {
    assert_ready_datagram_ignored(b"READY=10");
    for total in FIELD_END_LENGTHS {
        for trailing_newline in [false, true] {
            assert_ready_datagram_ignored(&padded_datagram(total, "READY=10", trailing_newline));
        }
    }
}

#[test]
fn notify_does_not_accept_ready_in_status_text() {
    assert_ready_datagram_ignored(b"STATUS=waiting to send READY=1");
}

#[test]
fn notify_does_not_accept_ready_truncated_mid_field() {
    // A complete datagram that stops inside the assignment: `READY=` has no value.
    assert_ready_datagram_ignored(b"STATUS=running\nREADY=");
}

#[test]
fn notify_accepts_an_exact_ready_field_with_or_without_other_fields() {
    use std::os::unix::net::UnixDatagram;

    let dir = TestDir::new("notify-field");
    let notify = NotifySocket::bind(&dir);
    let sender = UnixDatagram::unbound().expect("create sd_notify sender");
    let mut datagrams = vec![
        b"READY=1".to_vec(),
        b"STATUS=running\nREADY=1\nWATCHDOG=1".to_vec(),
    ];
    for total in FIELD_END_LENGTHS {
        for trailing_newline in [false, true] {
            datagrams.push(padded_datagram(total, "READY=1", trailing_newline));
        }
    }
    for datagram in datagrams {
        sender
            .send_to(&datagram, &notify.path)
            .expect("send READY fields");
        assert!(
            notify.wait_for("READY=1", Duration::from_secs(2)),
            "exact READY field must be accepted: {}-byte datagram, trailing newline: {}",
            datagram.len(),
            datagram.ends_with(b"\n")
        );
    }
}

#[test]
#[should_panic(expected = "does not fit the 4096-byte receive buffer")]
fn notify_fails_loudly_on_a_datagram_larger_than_the_receive_buffer() {
    use std::os::unix::net::UnixDatagram;

    let dir = TestDir::new("notify-field");
    let notify = NotifySocket::bind(&dir);
    let sender = UnixDatagram::unbound().expect("create sd_notify sender");
    let datagram = padded_datagram(4097, "READY=1", false);
    sender
        .send_to(&datagram, &notify.path)
        .expect("send oversized datagram");
    let _ = notify.wait_for("READY=1", Duration::from_secs(2));
}

#[test]
fn no_pidfd_cleanup_kills_and_reaps_child() {
    let child = Command::new("cat")
        .stdin(Stdio::piped())
        .spawn()
        .expect("start child that waits for input");
    let status = child::kill_and_reap_without_pidfd(child).expect("bounded no-pidfd cleanup");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}

fn connected(dir: &TestDir) -> IpcClient {
    let sock = control_socket(dir);
    let mut client = IpcClient::connect_ready(&sock).expect("connect control.sock after READY");
    let hello = client.hello();
    assert_eq!(
        hello["result"]["protocol"], "cerastream-ipc/1",
        "hello: {hello}"
    );
    client
}

fn config(dir: &TestDir) -> PathBuf {
    // Preview off: its FIXED port 9997 races concurrent engines under nextest.
    dir.write_config(
        "[general]\nmin_bitrate = 500\nmax_bitrate = 6000\nbalancer = \"adaptive\"\n\n\
         [srt]\nlatency = 200\n\n[preview]\nenabled = false\n",
    )
}

fn listening_receiver(dir: &TestDir, plugins: &Plugins, port: u16) -> OwnedChild {
    let (events, output) = UnixStream::pair().expect("SRT receiver event stream");
    let (playing, ready) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut playing = Some(playing);
        for line in BufReader::new(events).lines() {
            let line = line.expect("read SRT receiver bus");
            // srtsrc opens the listener on READY → PAUSED; PLAYING proves it worked.
            if let Some(playing) = playing.take_if(|_| {
                line.contains("from element \"pipeline0\" (state-changed)")
                    && line.contains("new-state=(GstState)playing,")
            }) {
                let _ = playing.send(());
            }
        }
    });
    let receiver = OwnedChild::spawn(
        "SRT receiver",
        plugins
            .env(&mut Command::new("stdbuf"))
            .args(["-oL", "gst-launch-1.0", "-m", "srtsrc"])
            .arg(format!(
                "uri=srt://127.0.0.1:{port}?mode=listener&latency=200"
            ))
            .args(["!", "filesink", "async=false"])
            .arg(format!("location={}", dir.join("restart.ts").display()))
            .stdout(Stdio::from(OwnedFd::from(output))),
    );
    ready.recv_timeout(RECEIVER_PLAYING_TIMEOUT).unwrap_or_else(|error| {
        panic!("SRT receiver never reached PLAYING on {port} within {RECEIVER_PLAYING_TIMEOUT:?}: {error}")
    });
    receiver
}

fn enumeration_barrier(log: &str, expected_ids: &[&str]) -> Option<usize> {
    log.find("device enumeration settled after")
        .or_else(|| log.find("device enumeration did not settle"))
        .or_else(|| {
            // An unavailable monitor is a terminal outcome only in empty mode.
            if expected_ids.is_empty() {
                log.find("device monitor unavailable")
            } else {
                None
            }
        })
}

fn enumeration_log(dir: &TestDir, ready_log: Receiver<()>) -> String {
    // Both lines arrive on the same stream in program order; the READY
    // datagram on the other socket may have arrived before either log line.
    ready_log
        .recv_timeout(READY_LOG_TIMEOUT)
        .unwrap_or_else(|e| panic!("no READY log after READY datagram: {e}\n{}", read_log(dir)));
    read_log(dir)
}

#[test]
fn ready_is_not_announced_before_device_enumeration_settles() {
    with_graph(
        "ready_is_not_announced_before_device_enumeration_settles",
        "restart-order",
        check_ready_order,
    );
}

fn check_ready_order(dir: &TestDir, plugins: &Plugins, runtime: &Path, expected_ids: &[&str]) {
    let cfg = config(dir);
    let notify = NotifySocket::bind(dir);

    let (engine, ready_log) = spawn_isolated(dir, &cfg, &notify, plugins, runtime);
    assert!(
        notify.wait_for("READY=1", Duration::from_secs(15)),
        "engine never signalled READY=1\n{}",
        read_log(dir)
    );

    let log = enumeration_log(dir, ready_log);
    let settled = enumeration_barrier(&log, expected_ids);
    let ready = log.find("READY=1");
    let (settled, ready) = (
        settled.unwrap_or_else(|| panic!("no enumeration-barrier line in log:\n{log}")),
        ready.unwrap_or_else(|| panic!("no READY=1 line in log:\n{log}")),
    );
    assert!(
        settled < ready,
        "enumeration barrier must resolve BEFORE READY=1, got settled@{settled} ready@{ready}:\n{log}"
    );

    assert!(
        engine.stop(Signal::TERM).success(),
        "engine shutdown failed"
    );
}

#[test]
fn kill9_restart_exposes_a_complete_device_list_and_accepts_a_start() {
    with_graph(
        "kill9_restart_exposes_a_complete_device_list_and_accepts_a_start",
        "restart-complete",
        check_restart,
    );
}

fn check_restart(dir: &TestDir, plugins: &Plugins, runtime: &Path, expected_ids: &[&str]) {
    let cfg = config(dir);

    // --- First instance: come up, then die ungracefully. ---
    let first_notify = NotifySocket::bind(dir);
    let (first, _first_ready_log) = spawn_isolated(dir, &cfg, &first_notify, plugins, runtime);
    assert!(
        first_notify.wait_for("READY=1", Duration::from_secs(15)),
        "first instance never signalled READY=1\n{}",
        read_log(dir)
    );
    let baseline = device_ids(connected(dir).call("list-devices", None));

    assert_eq!(first.stop(Signal::KILL).signal(), Some(libc::SIGKILL));
    std::fs::remove_file(dir.join("engine.log")).expect("clear the first engine's log");

    let port = free_udp_port();
    let receiver = listening_receiver(dir, plugins, port);
    let start = json!({
        "pipeline": "generic_test_pattern",
        "srt": {"host": "127.0.0.1", "port": port, "latency_ms": 200},
        "bitrate": {"min_bitrate": 500, "max_bitrate": 6000}
    });

    // --- Second instance: readiness must imply completeness. ---
    let notify = NotifySocket::bind(dir);
    let (second, ready_log) = spawn_isolated(dir, &cfg, &notify, plugins, runtime);
    assert!(
        notify.wait_for("READY=1", Duration::from_secs(15)),
        "restarted engine never signalled READY=1\n{}",
        read_log(dir)
    );
    let ready_at = Instant::now();

    let mut client = connected(dir);
    // Request the READY snapshot first, then queue START without waiting for
    // that reply. No receiver setup or settlement wait belongs on this edge.
    let ready_list = client.send("list-devices", None);
    let start_id = client.send("start", Some(start));
    let at_ready = device_ids(client.reply(ready_list, "list-devices"));
    let observed_within = ready_at.elapsed();
    let started = client.reply(start_id, "start");
    assert_eq!(
        started["result"]["state"],
        "streaming",
        "start immediately after restart was rejected: {started}\n{}",
        read_log(dir)
    );

    let stopped = client.call("stop", None);
    assert_eq!(stopped["result"]["state"], "idle", "stop: {stopped}");

    let log = enumeration_log(dir, ready_log);
    assert!(
        log.contains("device enumeration settled after")
            || (expected_ids.is_empty() && log.contains("device monitor unavailable")),
        "device enumeration did not complete before resampling:\n{log}"
    );
    if !expected_ids.is_empty() {
        settlement::registry_round_trip(&mut client, dir, runtime, expected_ids);
    }
    let after_settle = device_ids(client.call("list-devices", None));

    assert_ready_list(&at_ready, &after_settle, observed_within, || read_log(dir));
    assert_eq!(
        at_ready,
        baseline,
        "restart lost devices the pre-crash instance had: before={baseline:?} after={at_ready:?}\n{}",
        read_log(dir)
    );
    assert_eq!(
        at_ready,
        expected_ids,
        "unexpected devices\n{}",
        read_log(dir)
    );

    receiver.stop(Signal::KILL);
    assert!(
        second.stop(Signal::TERM).success(),
        "engine shutdown failed"
    );

    if expected_ids.is_empty() {
        // The CI profile in .config/nextest.toml prints this although the test passes.
        println!(
            "RESTART_COMPLETENESS_NOT_CHECKED: there was no private PipeWire session, so all \
             device lists were empty and a device lost across the restart would go unnoticed. \
             See \"Missing test dependencies\" in docs/agents/build.md."
        );
    } else {
        println!("RESTART_COMPLETENESS_CHECKED ids={at_ready:?}");
    }
}
