//! Concurrent-start exclusivity (TOCTOU regression): two `start` calls racing on
//! separate IPC connections must yield exactly ONE streaming session — the loser
//! gets the typed already-streaming error, never a second orphaned pipeline. The
//! winner's session must actually egress, and a clean stop must still work after
//! the rejected attempt.

mod common;

use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::*;
use serde_json::{json, Value};

fn try_start(client: &mut IpcClient, port: u16) -> Value {
    client.call(
        "start",
        Some(json!({
            "pipeline": "generic_test_pattern",
            "srt": {"host": "127.0.0.1", "port": port, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000}
        })),
    )
}

#[test]
#[allow(
    clippy::needless_collect,
    reason = "both worker threads must be spawned before either is joined to preserve the start race"
)]
fn concurrent_starts_yield_exactly_one_session() {
    let dir = TestDir::new("race");
    let config = dir.write_config(
        "[general]\nmin_bitrate = 500\nmax_bitrate = 6000\nbalancer = \"adaptive\"\n\n[srt]\nlatency = 200\n",
    );
    let port = free_udp_port();
    let out = dir.join("received.ts");
    let mut receiver = spawn_srt_receiver(port, &out);
    std::thread::sleep(Duration::from_millis(700));

    let mut engine = spawn_engine(&dir, &config, None);
    let sock = control_socket(&dir);
    assert!(
        wait_for_path(&sock, Duration::from_secs(8)),
        "control.sock not created\n{}",
        read_log(&dir)
    );

    // Two independent connections racing the same start.
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let sock = sock.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut client =
                    IpcClient::connect(&sock, Duration::from_secs(5)).expect("connect");
                let hello = client.hello();
                assert_eq!(hello["result"]["protocol"], "cerastream-ipc/1");
                barrier.wait();
                try_start(&mut client, port)
            })
        })
        .collect();
    let outcomes: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    let winners = outcomes
        .iter()
        .filter(|o| o["result"]["state"] == "streaming")
        .count();
    let losers = outcomes.iter().filter(|o| !o["error"].is_null()).count();
    assert_eq!(
        (winners, losers),
        (1, 1),
        "expected exactly one streaming + one rejected, got: {outcomes:?}\n{}",
        read_log(&dir)
    );

    // The surviving session actually egresses.
    for _ in 0..50 {
        if file_len(&out) > 20_000 {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        file_len(&out) > 20_000,
        "winner session not egressing\n{}",
        read_log(&dir)
    );

    // A clean stop still works after the rejected attempt.
    let mut client = IpcClient::connect(&sock, Duration::from_secs(5)).expect("connect");
    client.hello();
    let stopped = client.call("stop", None);
    assert_eq!(stopped["result"]["state"], "idle", "stop: {stopped}");

    let code = sigterm_wait(&mut engine, Duration::from_secs(10));
    assert_eq!(
        code,
        Some(0),
        "engine exit after SIGTERM\n{}",
        read_log(&dir)
    );
    let _ = receiver.kill();
    let _ = receiver.wait();
}
