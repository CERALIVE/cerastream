//! Crash-restart test (Task 29): a `kill -9` leaves a stale `control.sock`; the
//! restarted engine must clear it, bind cleanly, and stream again — systemd is the
//! sole restart authority, so the engine has to tolerate the ungraceful death of
//! its predecessor (ADR-0002 §Reconnect / ADR-0005).

mod common;

use std::time::Duration;

use common::*;
use serde_json::json;

fn start_streaming(dir: &TestDir, port: u16) -> (std::process::Child, IpcClient) {
    let config_path = dir.join("config.toml");
    let engine = spawn_engine(dir, &config_path, None);
    let sock = control_socket(dir);
    assert!(
        wait_for_path(&sock, Duration::from_secs(8)),
        "control.sock not created\n{}",
        read_log(dir)
    );
    let mut client =
        IpcClient::connect(&sock, Duration::from_secs(5)).expect("connect control.sock");
    let hello = client.hello();
    assert_eq!(
        hello["result"]["protocol"], "cerastream-ipc/1",
        "hello: {hello}"
    );
    let started = client.call(
        "start",
        Some(json!({
            "pipeline": "generic_test_pattern",
            "srt": {"host": "127.0.0.1", "port": port, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000}
        })),
    );
    assert_eq!(started["result"]["state"], "streaming", "start: {started}");
    (engine, client)
}

fn assert_grows(path: &std::path::Path, dir: &TestDir) {
    for _ in 0..50 {
        if file_len(path) > 20_000 {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!(
        "received file did not grow; SRT egress not flowing\n{}",
        read_log(dir)
    );
}

#[test]
fn kill9_leaves_stale_socket_restart_streams_again() {
    let dir = TestDir::new("crash");
    // Preview off: its FIXED port 9997 races concurrent engines under parallel
    // nextest, and the graceful "preview unavailable; Address already in use"
    // log line would false-trip the control-socket bind assertion below.
    dir.write_config(
        "[general]\nmin_bitrate = 500\nmax_bitrate = 6000\nbalancer = \"adaptive\"\n\n[srt]\nlatency = 200\n\n[preview]\nenabled = false\n",
    );

    // --- First instance: stream, then die ungracefully (kill -9). ---
    let port1 = free_udp_port();
    let out1 = dir.join("first.ts");
    let mut receiver1 = spawn_srt_receiver(port1, &out1);
    std::thread::sleep(Duration::from_millis(700));

    let (mut engine1, _client1) = start_streaming(&dir, port1);
    assert_grows(&out1, &dir);

    let _ = std::process::Command::new("kill")
        .args(["-9", &engine1.id().to_string()])
        .status();
    let _ = engine1.wait();
    let _ = receiver1.kill();
    let _ = receiver1.wait();

    // The ungraceful death leaves the UDS file behind.
    let sock = control_socket(&dir);
    assert!(sock.exists(), "expected a stale control.sock after kill -9");

    // Replace the per-instance engine log so the restart's bind is observed fresh.
    let _ = std::fs::remove_file(dir.join("engine.log"));

    // --- Second instance: same socket dir, stale file present. ---
    let port2 = free_udp_port();
    let out2 = dir.join("second.ts");
    let mut receiver2 = spawn_srt_receiver(port2, &out2);
    std::thread::sleep(Duration::from_millis(700));

    let (mut engine2, mut client2) = start_streaming(&dir, port2);
    assert_grows(&out2, &dir);

    let log = read_log(&dir);
    assert!(
        !log.to_lowercase().contains("address already in use"),
        "restart hit a stale-socket bind error:\n{log}"
    );
    assert!(
        log.contains("control plane listening"),
        "restart did not rebind the control socket:\n{log}"
    );

    // Graceful teardown of the restarted instance.
    let stopped = client2.call("stop", None);
    assert_eq!(stopped["result"]["state"], "idle", "stop: {stopped}");
    let code = sigterm_wait(&mut engine2, Duration::from_secs(10));
    assert_eq!(
        code,
        Some(0),
        "restarted engine did not exit 0\n{}",
        read_log(&dir)
    );

    let _ = receiver2.kill();
    let _ = receiver2.wait();

    let (clean, summary) = ffprobe_clean(&out2);
    assert!(clean, "restarted stream is not ffprobe-clean:\n{summary}");

    eprintln!(
        "crash-restart OK: stale socket cleared, second stream {}B ffprobe:\n{summary}",
        file_len(&out2)
    );
}
