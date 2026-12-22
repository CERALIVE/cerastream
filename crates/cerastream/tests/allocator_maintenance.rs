#![cfg(all(target_os = "linux", target_env = "gnu"))]

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::plugins::Plugins;

struct EngineProcess(Child);

impl Drop for EngineProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn default_engine_trims_on_supervision_tick_and_keeps_ipc_responsive() {
    // Given the real engine process with no allocator override and no stream.
    let dir = common::TestDir::new("allocator-maintenance");
    let config = dir.write_config("[preview]\nenabled = false\n");
    let plugins = Plugins::new(&dir, &Plugins::installed_dir());
    let mut engine = EngineProcess(
        plugins
            .env(
                Command::new(common::BIN)
                    .args(["run", "--config"])
                    .arg(config),
            )
            .env("CERASTREAM_IPC_DIR", &dir.path)
            .env_remove("CERASTREAM_ALLOCATOR_POLICY")
            .env_remove("NOTIFY_SOCKET")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("engine"),
    );
    let (send, receive) = mpsc::channel();
    let stderr = engine.0.stderr.take().expect("stderr");
    let log_reader = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let line = line.expect("engine log line");
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let socket = common::control_socket(&dir);
    assert!(common::wait_for_path(&socket, Duration::from_secs(8)));
    let mut client = common::IpcClient::connect(&socket, Duration::from_secs(3)).expect("IPC");
    assert_eq!(client.hello()["result"]["protocol"], "cerastream-ipc/1");

    // When the unshortened production interval elapses, await the completion event.
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let line = receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("periodic completion before deadline");
        if line.starts_with("allocator-trim: trigger=periodic ") {
            assert!(line.contains("released="));
            let micros = line.split("elapsed_us=").nth(1).expect("duration");
            micros.parse::<u128>().expect("numeric duration");
            eprintln!("observed native completion: {line}");
            break;
        }
    }

    // Then the same process still serves IPC and exits cleanly on SIGTERM.
    assert!(engine.0.try_wait().expect("process status").is_none());
    assert!(client.call("list-devices", None).get("result").is_some());
    assert_eq!(
        common::sigterm_wait(&mut engine.0, Duration::from_secs(10)),
        Some(0)
    );
    log_reader.join().expect("log reader");
}
