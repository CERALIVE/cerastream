use std::fs;
use std::mem::MaybeUninit;

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

use super::*;

const BUDGET: Duration = Duration::from_secs(8);

#[test]
fn history_write_error_cannot_hold_the_service_open_after_sigterm() {
    with_graph(
        "previous_stream::history_write_error_cannot_hold_the_service_open_after_sigterm",
        "history-stderr",
        |dir, plugins, runtime, _| {
            let cfg = config(dir);
            let notify = NotifySocket::bind(dir);
            let port = free_udp_port();
            let receiver = listening_receiver(dir, plugins, port);
            let state = dir.join("state");
            // An existing directory cannot be atomically replaced by the regular
            // history file, even on a privileged test runner.
            fs::create_dir_all(state.join("last-stream.json")).unwrap();
            let sink = dir.join("hold-history-stderr.so");
            let compiled = Command::new("cc")
                .args(["-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-o"])
                .arg(&sink)
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/restart_completeness/hold_history_stderr.c"
                ))
                .arg("-ldl")
                .output()
                .expect("compile the history-only diagnostic sink");
            assert!(compiled.status.success(), "{compiled:?}");
            let engine = OwnedChild::spawn(
                "cerastream with history diagnostic backpressure",
                plugins
                    .env(&mut engine_command(dir, &cfg, Some(&notify)))
                    .env("PIPEWIRE_RUNTIME_DIR", runtime)
                    .env("PIPEWIRE_REMOTE", Fixture::Restart.remote())
                    .env("CERASTREAM_STATE_DIR", &state)
                    .env("LD_PRELOAD", sink),
            );
            assert!(notify.wait_for("READY=1", BUDGET), "{}", read_log(dir));
            let mut peer = connected(dir);
            let stream = start_scoped(&mut peer, port);
            let log_events = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).unwrap();
            inotify::add_watch(&log_events, dir.join("engine.log"), WatchFlags::MODIFY).unwrap();
            let stopped = peer.call(
                "stop",
                Some(json!({"attempt_id":stream,"cause":"operator"})),
            );
            assert_eq!(stopped["result"]["attempt_id"], stream, "{stopped}");
            // This test owns exit, not whether retirement settled before the RPC
            // budget. Either reply proves the scoped Stop was accepted.
            assert!(
                matches!(
                    stopped["result"]["outcome"].as_str(),
                    Some("released" | "retiring")
                ),
                "{stopped}"
            );

            // Only send SIGTERM after the history warning reaches the held sink.
            await_parked_diagnostic(&log_events, dir);
            let exited = std::panic::catch_unwind(move || engine.stop(Signal::TERM));
            let log = read_log(dir);
            assert!(exited.is_ok_and(|status| status.success()), "{log}");
            assert!(notify.wait_for("STOPPING=1", BUDGET), "{log}");
            assert!(
                log.contains("MESSAGE=last-stream: 1 write error(s), dropped 0 queued fact(s)"),
                "{log}"
            );
            receiver.stop(Signal::KILL);
        },
    );
}

fn await_parked_diagnostic(fd: &OwnedFd, dir: &TestDir) {
    let deadline = Instant::now() + BUDGET;
    let mut ready = [PollFd::new(fd, PollFlags::IN)];
    let mut buffer = [MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(fd, &mut buffer);
    loop {
        let log = read_log(dir);
        if log.contains("history stderr write parked")
            || log.contains("MESSAGE=last-stream: 1 write error(s)")
        {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert_ne!(
            poll(&mut ready, Some(&Timespec::try_from(left).unwrap())).unwrap(),
            0,
            "history diagnostic never reached the held sink:\n{log}"
        );
        while events.next().is_ok() {}
    }
}

fn start_scoped(peer: &mut IpcClient, port: u16) -> Value {
    let capabilities = peer.call("get-capabilities", None);
    assert!(capabilities.get("result").is_some(), "{capabilities}");
    let prepared = peer.call("prepare-start", None);
    let stream = &prepared["result"]["attempt_id"];
    assert!(stream.is_string(), "{prepared}");
    let started = peer.call(
        "start",
        Some(json!({
            "attempt_id": stream,
            "pipeline": "generic_test_pattern",
            "srt": {"host": "127.0.0.1", "port": port, "latency_ms": 200},
            "bitrate": {"min_bitrate": 500, "max_bitrate": 6000}
        })),
    );
    assert_eq!(started["result"]["state"], "streaming", "{started}");
    stream.clone()
}

#[test]
fn e7_scoped_stop_survives_sigkill_and_is_reported_by_the_replacement() {
    let name =
        "previous_stream::e7_scoped_stop_survives_sigkill_and_is_reported_by_the_replacement";
    with_graph(name, "history", |dir, plugins, runtime, _| {
        let cfg = config(dir);
        let notify = NotifySocket::bind(dir);
        let port = free_udp_port();
        let receiver = listening_receiver(dir, plugins, port);
        let state = dir.join("state");
        fs::create_dir(&state).unwrap();
        let boot = || {
            let mut command = engine_command(dir, &cfg, Some(&notify));
            plugins.env(&mut command);
            let child = OwnedChild::spawn(
                "cerastream history",
                command
                    .env("PIPEWIRE_RUNTIME_DIR", runtime)
                    .env("PIPEWIRE_REMOTE", Fixture::Restart.remote())
                    .env("CERASTREAM_STATE_DIR", &state),
            );
            assert!(notify.wait_for("READY=1", BUDGET), "{}", read_log(dir));
            let peer = IpcClient::connect_ready(&control_socket(dir)).unwrap();
            (child, peer)
        };

        let (first, mut peer) = boot();
        let hello = peer.hello();
        let instance = &hello["result"]["instance_id"];
        assert!(instance.is_string(), "{hello}");
        assert_eq!(hello["result"].get("previous_stream"), None, "{hello}");
        let stream = start_scoped(&mut peer, port);

        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).unwrap();
        inotify::add_watch(&fd, &state, WatchFlags::MOVED_TO).unwrap();
        let stopped = peer.call(
            "stop",
            Some(json!({"attempt_id":stream, "cause":"operator"})),
        );
        assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
        let record = await_terminal_rename(&fd, &state);
        assert_eq!(record["instance_id"], *instance);
        assert_eq!(record["stream_id"], stream);
        assert_eq!(record["cause"], "operator");
        assert_eq!(record["end"]["outcome"], "released");
        assert!(record["end"]["live_ms"].is_u64(), "{record}");
        assert_eq!(
            first.stop(Signal::KILL).signal(),
            Some(Signal::KILL.as_raw())
        );
        drop(peer);

        let (second, mut peer) = boot();
        let hello = peer.hello();
        assert!(hello["result"]["instance_id"].is_string(), "{hello}");
        assert_ne!(hello["result"]["instance_id"], *instance);
        assert_eq!(hello["result"]["previous_stream"], record, "{hello}");
        assert!(second.stop(Signal::TERM).success(), "{}", read_log(dir));
        receiver.stop(Signal::KILL);
    });
}

fn await_terminal_rename(fd: &OwnedFd, state: &Path) -> Value {
    let deadline = Instant::now() + BUDGET;
    let mut ready = [PollFd::new(fd, PollFlags::IN)];
    let mut buffer = [MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(fd, &mut buffer);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert_ne!(
            poll(&mut ready, Some(&Timespec::try_from(left).unwrap())).unwrap(),
            0,
            "last-stream.json never received the terminal Stop record"
        );
        loop {
            let event = match events.next() {
                Ok(event) => event,
                Err(rustix::io::Errno::AGAIN) => break,
                Err(error) => panic!("read state directory notification: {error}"),
            };
            if event
                .file_name()
                .is_some_and(|name| name.to_bytes() == b"last-stream.json")
            {
                let value: Value =
                    serde_json::from_slice(&fs::read(state.join("last-stream.json")).unwrap())
                        .unwrap();
                if value.get("end").is_some() {
                    return value;
                }
            }
        }
    }
}
