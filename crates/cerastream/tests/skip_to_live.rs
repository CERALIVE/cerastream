mod common;

use std::process::Child;
use std::time::{Duration, Instant};

use common::*;
use serde_json::json;

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(budget: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    ready()
}

#[test]
fn skip_to_live_is_reported_over_real_ipc_during_outage_and_recovery() {
    // Given a real engine, software encode and SRT receiver with disk spooling off.
    let dir = TestDir::new("skip-count");
    let config = dir.write_config(
        "[general]\nmin_bitrate = 500\nmax_bitrate = 6000\n\
         balancer = \"fixed\"\n[srt]\nlatency = 200\n[spool]\nenabled = false\n",
    );
    let port = free_udp_port();
    let pre = dir.join("before.ts");
    let receiver = OwnedChild(spawn_srt_receiver(port, &pre));
    let mut engine = OwnedChild(spawn_engine(&dir, &config, None));
    let socket = control_socket(&dir);
    assert!(
        wait_for_path(&socket, Duration::from_secs(8)),
        "{}",
        read_log(&dir)
    );
    let mut client = IpcClient::connect(&socket, Duration::from_secs(5)).unwrap();
    client.hello();
    client.subscribe();
    let started = client.call(
        "start",
        Some(json!({
            "pipeline": "generic_test_pattern",
            "srt": {"host": "127.0.0.1", "port": port, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000, "balancer": "fixed"}
        })),
    );
    assert_eq!(started["result"]["state"], "streaming", "{started}");
    assert!(wait_until(Duration::from_secs(12), || file_len(&pre) > 20_000));
    assert!(client
        .events()
        .iter()
        .any(|event| event["active_encode"]["skip_to_live"] == 0));

    // When the receiver disappears long enough for an age discard, then IPC reports it.
    drop(receiver);
    assert!(
        wait_until(Duration::from_secs(30), || {
            client.events().iter().any(|event| {
                event["active_encode"]["skip_to_live"]
                    .as_u64()
                    .is_some_and(|n| n > 0)
            })
        }),
        "no skip reported during outage\n{}",
        read_log(&dir)
    );
    let post = dir.join("after.ts");
    let _receiver = OwnedChild(spawn_srt_receiver(port, &post));
    assert!(
        wait_until(Duration::from_secs(45), || file_len(&post) > 20_000),
        "no receiver recovery\n{}",
        read_log(&dir)
    );
    assert!(
        engine.0.try_wait().unwrap().is_none(),
        "engine must survive the outage"
    );

    let counts: Vec<u64> = client
        .events()
        .iter()
        .filter_map(|event| event["active_encode"]["skip_to_live"].as_u64())
        .collect();
    assert!(
        counts.windows(2).all(|pair| pair[0] <= pair[1]),
        "{counts:?}"
    );
    assert!(
        counts.last().is_some_and(|n| *n > 0),
        "reconnect must retain the count"
    );
    let stopped = client.call("stop", None);
    assert_eq!(stopped["result"]["state"], "idle");
    assert_eq!(
        sigterm_wait(&mut engine.0, Duration::from_secs(10)),
        Some(0)
    );
}
