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

mod common;

use std::time::{Duration, Instant};

use common::*;
use serde_json::json;

/// How long after readiness the list is re-sampled to prove it was already
/// complete. Comfortably past the registry debounce (250 ms) plus a monitor poll.
const SETTLE_MARGIN: Duration = Duration::from_millis(1500);

/// Ceiling for the engine's log write to land after its notify datagram. Two
/// consecutive statements in `run.rs`, so this is a scheduling delay, not work.
const LOG_FLUSH_BUDGET: Duration = Duration::from_secs(5);

fn device_ids(client: &mut IpcClient) -> Vec<String> {
    let reply = client.call("list-devices", None);
    let mut ids: Vec<String> = reply["result"]["devices"]
        .as_array()
        .map(|devices| {
            devices
                .iter()
                .filter_map(|d| d["input_id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

fn connected(dir: &TestDir) -> IpcClient {
    let sock = control_socket(dir);
    let mut client =
        IpcClient::connect(&sock, Duration::from_secs(5)).expect("connect control.sock");
    let hello = client.hello();
    assert_eq!(
        hello["result"]["protocol"], "cerastream-ipc/1",
        "hello: {hello}"
    );
    client
}

fn config(dir: &TestDir) -> std::path::PathBuf {
    // Preview off: its FIXED port 9997 races concurrent engines under nextest.
    dir.write_config(
        "[general]\nmin_bitrate = 500\nmax_bitrate = 6000\nbalancer = \"adaptive\"\n\n\
         [srt]\nlatency = 200\n\n[preview]\nenabled = false\n",
    )
}

#[test]
fn ready_is_not_announced_before_device_enumeration_settles() {
    let dir = TestDir::new("restart-order");
    let cfg = config(&dir);
    let notify = NotifySocket::bind(&dir);

    let mut engine = spawn_engine(&dir, &cfg, Some(&notify));
    assert!(
        notify.wait_for("READY=1", Duration::from_secs(15)),
        "engine never signalled READY=1\n{}",
        read_log(&dir)
    );

    // The datagram above and the log line below are two independent sinks, and
    // `run.rs` sends the datagram BEFORE it prints — so the log can still be one
    // line short the instant `wait_for` returns. Judging the ORDER of two lines
    // is only meaningful once both have landed.
    let log = wait_for_log(&dir, LOG_FLUSH_BUDGET, |log| {
        (log.contains("device enumeration settled")
            || log.contains("device enumeration did not settle"))
            && log.contains("READY=1")
    });
    let settled = log
        .find("device enumeration settled")
        .or_else(|| log.find("device enumeration did not settle"));
    let ready = log.find("READY=1");
    let (settled, ready) = (
        settled.unwrap_or_else(|| panic!("no enumeration-barrier line in log:\n{log}")),
        ready.unwrap_or_else(|| panic!("no READY=1 line in log:\n{log}")),
    );
    assert!(
        settled < ready,
        "enumeration barrier must resolve BEFORE READY=1, got settled@{settled} ready@{ready}:\n{log}"
    );

    let _ = sigterm_wait(&mut engine, Duration::from_secs(10));
}

#[test]
fn kill9_restart_exposes_a_complete_device_list_and_accepts_a_start() {
    let dir = TestDir::new("restart-complete");
    let cfg = config(&dir);

    // --- First instance: come up, then die ungracefully. ---
    let first_notify = NotifySocket::bind(&dir);
    let mut first = spawn_engine(&dir, &cfg, Some(&first_notify));
    assert!(
        first_notify.wait_for("READY=1", Duration::from_secs(15)),
        "first instance never signalled READY=1\n{}",
        read_log(&dir)
    );
    let baseline = device_ids(&mut connected(&dir));

    let _ = std::process::Command::new("kill")
        .args(["-9", &first.id().to_string()])
        .status();
    let _ = first.wait();
    let _ = std::fs::remove_file(dir.join("engine.log"));

    // --- Second instance: readiness must imply completeness. ---
    let notify = NotifySocket::bind(&dir);
    let mut second = spawn_engine(&dir, &cfg, Some(&notify));
    assert!(
        notify.wait_for("READY=1", Duration::from_secs(15)),
        "restarted engine never signalled READY=1\n{}",
        read_log(&dir)
    );
    let ready_at = Instant::now();

    let mut client = connected(&dir);
    let at_ready = device_ids(&mut client);
    let observed_within = ready_at.elapsed();

    // The whole point: what an orchestrator sees on the READY edge is already the
    // final set. Re-sampling well past the debounce must not reveal more hardware.
    std::thread::sleep(SETTLE_MARGIN);
    let after_settle = device_ids(&mut client);

    assert_eq!(
        at_ready,
        after_settle,
        "list-devices at READY was INCOMPLETE: saw {at_ready:?} at +{}ms, \
         but {after_settle:?} after a further {}ms\n{}",
        observed_within.as_millis(),
        SETTLE_MARGIN.as_millis(),
        read_log(&dir)
    );
    assert_eq!(
        at_ready,
        baseline,
        "restart lost devices the pre-crash instance had: before={baseline:?} after={at_ready:?}\n{}",
        read_log(&dir)
    );

    // A start must be accepted immediately — no stale held-device state from the
    // killed predecessor may block it. `generic_test_pattern` needs no hardware,
    // so this cell is meaningful on a device-less CI host too.
    let port = free_udp_port();
    let out = dir.join("restart.ts");
    let mut receiver = spawn_srt_receiver(port, &out);
    std::thread::sleep(Duration::from_millis(700));

    let started = client.call(
        "start",
        Some(json!({
            "pipeline": "generic_test_pattern",
            "srt": {"host": "127.0.0.1", "port": port, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000}
        })),
    );
    assert_eq!(
        started["result"]["state"],
        "streaming",
        "start immediately after restart was rejected: {started}\n{}",
        read_log(&dir)
    );

    let stopped = client.call("stop", None);
    assert_eq!(stopped["result"]["state"], "idle", "stop: {stopped}");
    let _ = receiver.kill();
    let _ = receiver.wait();
    let _ = sigterm_wait(&mut second, Duration::from_secs(10));

    eprintln!(
        "restart-completeness OK: {} device(s) complete at READY (+{}ms), start accepted",
        at_ready.len(),
        observed_within.as_millis()
    );
}
