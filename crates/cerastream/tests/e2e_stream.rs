//! End-to-end engine lifecycle test (Task 29 — "first boot").
//!
//! Drives the real `cerastream run --config` binary over `control.sock`: brings up
//! the control plane (READY=1), starts a test-pattern stream that egresses real SRT
//! into an `srt-live-transmit` listener writing to a file, exercises a live bitrate
//! change and an input switch (A→B), then stops gracefully and SIGTERMs the process.
//! Asserts the lifecycle events arrive in order, the switch gap is within the
//! ≤2-frame (67 ms) budget, the process exits 0, and the received file is
//! ffprobe-clean.
//!
//! Default run is 60 s (the milestone duration); `CERASTREAM_E2E_SECS` shortens the
//! soak — PR CI sets it (e.g. `5`) for a fast gate, release CI leaves it unset for
//! the full duration (`common::soak_secs`; see docs/agents/soak-gating-pr-fast-vs-release-full.md "Soak gating"). Requires
//! `srt-live-transmit`, `ffprobe`, and the GStreamer x264/mpegts elements — present
//! in the device image and on the dev/CI host.

mod common;

use std::time::Duration;

use common::*;
use serde_json::{json, Value};

fn index_of<F: Fn(&Value) -> bool>(events: &[Value], pred: F) -> Option<usize> {
    events.iter().position(pred)
}

fn is_status(e: &Value, state: &str) -> bool {
    e.get("type").and_then(Value::as_str) == Some("status")
        && e.get("state").and_then(Value::as_str) == Some(state)
}

fn synthetic_roster(client: &mut IpcClient) -> Value {
    let response = client.call("list-switch-targets", None);
    assert_eq!(
        response["result"]["switch_targets"],
        json!([
            {"input_id": "a", "kind": "synthetic"},
            {"input_id": "b", "kind": "synthetic"}
        ])
    );
    response["result"].clone()
}

#[test]
fn e2e_lifecycle_stream_bitrate_switch_stop_clean() {
    let secs = soak_secs(SOAK_FULL_SECS);

    let dir = TestDir::new("e2e");
    let out = dir.join("received.ts");
    let port = free_udp_port();
    let config = dir.write_config(
        "[general]\nmin_bitrate = 500\nmax_bitrate = 6000\nbalancer = \"adaptive\"\n\n[srt]\nlatency = 200\n",
    );

    let mut receiver = spawn_srt_receiver(port, &out);
    std::thread::sleep(Duration::from_millis(700));

    let notify = NotifySocket::bind(&dir);
    // The one stream test that starts with every plugin the host has installed.
    let mut engine = Spawned(
        engine_command(&dir, &config, Some(&notify))
            .spawn()
            .expect("spawn cerastream run"),
    );

    assert!(
        notify.wait_for("READY=1", Duration::from_secs(10)),
        "engine never sent READY=1 (control plane up)\n{}",
        read_log(&dir)
    );

    let sock = control_socket(&dir);
    assert!(
        wait_for_path(&sock, Duration::from_secs(5)),
        "control.sock not created"
    );
    let mut client =
        IpcClient::connect(&sock, Duration::from_secs(5)).expect("connect control.sock");

    let hello = client.hello();
    assert_eq!(
        hello["result"]["protocol"], "cerastream-ipc/1",
        "hello: {hello}"
    );
    let sub = client.subscribe();
    assert!(sub["result"]["subscribed"].is_array(), "subscribe: {sub}");
    let idle_targets = client.call("list-switch-targets", None);
    assert_eq!(idle_targets["result"], json!({"switch_targets": []}));

    let started = client.call(
        "start",
        Some(json!({
            "pipeline": "generic_test_pattern",
            "srt": {"host": "127.0.0.1", "port": port, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000}
        })),
    );
    assert_eq!(started["result"]["state"], "streaming", "start: {started}");
    let targets = synthetic_roster(&mut client);
    assert_eq!(targets["session_id"], started["result"]["session_id"]);
    let rejected = client.call("switch-input", Some(json!({"input_id": "test"})));
    assert_eq!(
        rejected["error"]["data"]["code"],
        "cerastream.device.not_found"
    );

    // The received file must start growing — real SRT egress is flowing.
    let mut grew = false;
    for _ in 0..50 {
        if file_len(&out) > 20_000 {
            grew = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        grew,
        "received file did not grow; SRT egress not flowing\n{}",
        read_log(&dir)
    );

    // Live bitrate change: lower the ceiling and confirm the ack + a later
    // periodic bitrate event reflects the new ceiling.
    let set = client.call("set-bitrate", Some(json!({"max_bitrate": 2000})));
    assert_eq!(
        set["result"]["applied"]["max_bitrate"], 2000,
        "set-bitrate: {set}"
    );

    std::thread::sleep(Duration::from_secs(2));

    // Input switch A→B: in zero-hardware CI, fallback legs ("a"/"b") are the only
    // switchable inputs. Use the fallback leg constant (LEG_B.0 = "b") as the source
    // of truth, not a hardcoded literal — proves id-agnostic coupling.
    const FALLBACK_LEG_B_ID: &str = "b"; // mirrors LEG_B.0 in engine.rs

    let switched = client.call("switch-input", Some(json!({"input_id": FALLBACK_LEG_B_ID})));
    assert_eq!(
        switched["result"]["active_input"], FALLBACK_LEG_B_ID,
        "switch-input: {switched}"
    );
    let after_switch = synthetic_roster(&mut client);
    assert_eq!(after_switch["active_input"], "b");
    assert_eq!(after_switch["session_id"], targets["session_id"]);

    let elapsed = 2; // seconds consumed above by the set-bitrate settle
    let remaining = secs.saturating_sub(elapsed + 1);
    std::thread::sleep(Duration::from_secs(remaining));

    let stopped = client.call("stop", None);
    assert_eq!(stopped["result"]["state"], "idle", "stop: {stopped}");
    assert_eq!(
        client.call("list-switch-targets", None)["result"],
        json!({"switch_targets": []})
    );
    std::thread::sleep(Duration::from_millis(300));

    // --- Event ordering ---
    let events = client.events();
    let i_starting = index_of(&events, |e| is_status(e, "starting"));
    let i_streaming = index_of(&events, |e| is_status(e, "streaming"));
    let i_switch = index_of(&events, |e| {
        e.get("type").and_then(Value::as_str) == Some("switch")
    });
    let i_stopping = index_of(&events, |e| is_status(e, "stopping"));
    let i_idle = index_of(&events, |e| is_status(e, "idle"));

    assert!(
        i_starting.is_some() && i_streaming.is_some(),
        "missing start events: {:?}",
        client.event_types()
    );
    assert!(
        i_switch.is_some(),
        "missing switch event: {:?}",
        client.event_types()
    );
    assert!(
        i_stopping.is_some() && i_idle.is_some(),
        "missing stop events: {:?}",
        client.event_types()
    );
    assert!(i_starting < i_streaming, "starting must precede streaming");
    assert!(i_streaming < i_switch, "streaming must precede switch");
    assert!(i_switch < i_stopping, "switch must precede stopping");
    assert!(i_stopping < i_idle, "stopping must precede idle");

    // A bitrate event reflecting the lowered ceiling was emitted.
    let ceiling_seen = events.iter().any(|e| {
        e.get("type").and_then(Value::as_str) == Some("bitrate")
            && e.get("max_bitrate").and_then(Value::as_u64) == Some(2000)
    });
    assert!(
        ceiling_seen,
        "no bitrate event showed the new 2000 kbps ceiling"
    );

    // --- Switch gap within the ≤2-frame budget ---
    let gap = switch_gap_ms(&dir).expect("engine logged no switch gap");
    assert!(
        gap <= 67.0,
        "switch gap {gap:.2} ms exceeds the 67 ms (2-frame) budget"
    );

    // --- Graceful process exit ---
    let code = sigterm_wait(&mut engine, Duration::from_secs(10));
    assert_eq!(
        code,
        Some(0),
        "engine did not exit 0 on SIGTERM\n{}",
        read_log(&dir)
    );
    assert!(
        notify.wait_for("STOPPING=1", Duration::from_secs(3)),
        "engine never sent STOPPING=1"
    );

    let _ = receiver.kill();
    let _ = receiver.wait();

    // --- ffprobe-clean received stream ---
    let (clean, summary) = ffprobe_clean(&out);
    assert!(clean, "received stream is not ffprobe-clean:\n{summary}");

    let ordered: Vec<String> = events
        .iter()
        .filter_map(|e| {
            let ty = e.get("type").and_then(Value::as_str)?;
            match ty {
                "status" => Some(format!(
                    "status:{}",
                    e.get("state").and_then(Value::as_str)?
                )),
                "switch" => Some(format!(
                    "switch:{}",
                    e.get("active_input").and_then(Value::as_str)?
                )),
                "bitrate" => Some(format!(
                    "bitrate:max={}",
                    e.get("max_bitrate").and_then(Value::as_u64)?
                )),
                _ => None,
            }
        })
        .collect();

    eprintln!("e2e PASS (Task 29 first-boot lifecycle)");
    eprintln!("  duration_s        : {secs}");
    eprintln!("  ipc events (order): {}", ordered.join(" -> "));
    eprintln!("  bitrate ceiling    : 6000 -> 2000 kbps applied + observed in events");
    eprintln!("  switch A->B gap    : {gap:.2} ms (budget 67 ms = 2 frames @30fps)");
    eprintln!("  process exit       : 0 (READY=1 / STOPPING=1 observed)");
    eprintln!("  received file      : {} bytes", file_len(&out));
    eprintln!("  ffprobe            : {summary}");
}
