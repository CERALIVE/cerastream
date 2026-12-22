//! Shared harness for the engine lifecycle tests: a blocking JSON-RPC client over
//! `control.sock`, an `srt-live-transmit` SRT-listener-to-file receiver, and the
//! `cerastream run --config` child driver. Artifacts go to a per-test tempdir under
//! the OS temp dir; the tests never write above the repo checkout root (Rule D).

#![allow(dead_code)]

use std::fs::File;
use std::io::{BufRead, BufReader, IoSliceMut, Read, Write};
use std::net::{Shutdown, UdpSocket};
use std::ops::{Deref, DerefMut};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvFlags};
use serde_json::{json, Value};

pub mod plugins;

pub const BIN: &str = env!("CARGO_BIN_EXE_cerastream");

/// A unique tempdir for one test's sockets, config, logs, and received stream.
pub struct TestDir {
    pub path: PathBuf,
}

impl TestDir {
    pub fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "cerastream-{tag}-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub fn write_config(&self, contents: &str) -> PathBuf {
        let p = self.join("config.toml");
        std::fs::write(&p, contents).expect("write config");
        p
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn unique() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

/// Grab a likely-free UDP port (SRT runs over UDP) by binding ephemeral and
/// releasing it.
pub fn free_udp_port() -> u16 {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral udp");
    sock.local_addr().expect("local addr").port()
}

/// The full release-CI soak length (seconds) for the long engine lifecycle tests.
/// PR CI sets `CERASTREAM_E2E_SECS` to a short value to trim the soak; release CI
/// (and a default local run) leaves it unset to soak for the full duration.
pub const SOAK_FULL_SECS: u64 = 60;

/// PR-fast vs release-full soak length, in seconds. Reads the shared
/// `CERASTREAM_E2E_SECS` knob: a parseable value shortens the soak (PR CI), an
/// unset/blank/garbage value falls back to `full` (release CI). One knob, read by
/// every soak test, so the two modes stay in lockstep. See docs/agents/soak-gating-pr-fast-vs-release-full.md "Soak gating".
pub fn soak_secs(full: u64) -> u64 {
    std::env::var("CERASTREAM_E2E_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(full)
}

/// A deliberate "settle" sleep for a soak test, scaled by the shared soak knob
/// against the [`SOAK_FULL_SECS`] reference. Release CI (knob unset) returns `full`
/// unchanged; a short PR-CI value scales it down proportionally with a 500 ms floor
/// — trimmed, never dropped. (The `wait_until` budgets are safety ceilings that
/// return early, not soaks, so they stay fixed regardless.)
pub fn soak_settle(full: Duration) -> Duration {
    let scale = (soak_secs(SOAK_FULL_SECS) as f64 / SOAK_FULL_SECS as f64).min(1.0);
    full.mul_f64(scale).max(Duration::from_millis(500))
}

/// A spawned engine or receiver, killed when the test lets go of it, also by a panic.
pub struct Spawned(pub Child);

impl Deref for Spawned {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Spawned {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawn `srt-live-transmit` as an SRT listener writing the received stream to
/// `out_path` (`file://con` → our captured stdout).
pub fn spawn_srt_receiver(port: u16, out_path: &Path) -> Spawned {
    let out = File::create(out_path).expect("create receiver output file");
    Spawned(
        Command::new("srt-live-transmit")
            .arg(format!("srt://:{port}?mode=listener&latency=200"))
            .arg("file://con")
            .stdout(Stdio::from(out))
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn srt-live-transmit (is it installed?)"),
    )
}

/// A bound `$NOTIFY_SOCKET` datagram receiver + its path, to assert the systemd
/// READY/STOPPING contract without systemd.
pub struct NotifySocket {
    pub sock: UnixDatagram,
    pub path: PathBuf,
}

impl NotifySocket {
    pub fn bind(dir: &TestDir) -> Self {
        let path = dir.join("notify.sock");
        let _ = std::fs::remove_file(&path);
        let sock = UnixDatagram::bind(&path).expect("bind notify socket");
        Self { sock, path }
    }

    /// Read datagrams until one contains the exact `field` or `budget` elapses.
    ///
    /// `sd_notify` assignments are newline-delimited, and a datagram that does not
    /// fit this buffer is one no engine can legitimately send, so an over-length
    /// datagram fails loudly instead of being scanned as a partial one.
    pub fn wait_for(&self, field: &str, budget: Duration) -> bool {
        const MAX_DATAGRAM: usize = 4096;
        let deadline = Instant::now() + budget;
        let mut buf = [0u8; MAX_DATAGRAM];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            self.sock
                .set_read_timeout(Some(remaining))
                .expect("set notify read deadline");
            // `MSG_TRUNC` reports the datagram's real length, so this check is exact.
            let received = recvmsg(
                &self.sock,
                &mut [IoSliceMut::new(&mut buf)],
                &mut RecvAncillaryBuffer::default(),
                RecvFlags::TRUNC,
            );
            match received {
                Ok(msg) => {
                    assert!(
                        msg.bytes <= MAX_DATAGRAM,
                        "notify datagram of {} bytes does not fit the {}-byte receive buffer",
                        msg.bytes,
                        MAX_DATAGRAM
                    );
                    if buf[..msg.bytes]
                        .split(|&byte| byte == b'\n')
                        .any(|candidate| candidate == field.as_bytes())
                    {
                        return true;
                    }
                }
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN | Errno::TIMEDOUT) => return false,
                Err(e) => panic!("receive {field} on notify socket: {e}"),
            }
        }
    }
}

/// Spawn `cerastream run --config <cfg>` with control.sock under `dir`, stderr
/// captured to `dir/engine.log`, and a fast watchdog cadence for tests.
///
/// The engine loads every plugin it can see before it opens control.sock. A desktop has
/// hundreds, and loading them reads the disk and opens the GPU, so whatever else the host
/// does there decides how long that takes. Show it only what a synthetic stream uses.
pub fn spawn_engine(dir: &TestDir, config: &Path, notify: Option<&NotifySocket>) -> Spawned {
    let plugins = plugins::Plugins::new(dir, &plugins::Plugins::installed_dir());
    Spawned(
        plugins
            .env(&mut engine_command(dir, config, notify))
            .spawn()
            .expect("spawn cerastream run"),
    )
}

pub fn engine_command(dir: &TestDir, config: &Path, notify: Option<&NotifySocket>) -> Command {
    let log = File::create(dir.join("engine.log")).expect("create engine log");
    let mut cmd = Command::new(BIN);
    cmd.arg("run")
        .arg("--config")
        .arg(config)
        .env("CERASTREAM_IPC_DIR", &dir.path)
        .env("CERASTREAM_WATCHDOG_PING_MS", "200")
        .env("CERASTREAM_RUN_TICK_MS", "100")
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    if let Some(n) = notify {
        cmd.env("NOTIFY_SOCKET", &n.path);
    } else {
        cmd.env_remove("NOTIFY_SOCKET");
    }
    cmd
}

pub fn control_socket(dir: &TestDir) -> PathBuf {
    dir.join("control.sock")
}

pub fn wait_for_path(path: &Path, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    path.exists()
}

pub fn read_log(dir: &TestDir) -> String {
    std::fs::read_to_string(dir.join("engine.log")).unwrap_or_default()
}

/// Poll the engine log until `ready` accepts a snapshot, or `budget` elapses.
/// Returns the last snapshot read either way, so the caller still owns the
/// assertion (and can print the log verbatim when it fails).
///
/// Observing an sd_notify datagram is NOT observing the log line describing the
/// same event: they are two independent sinks, and `run.rs` sends the datagram
/// BEFORE it prints. A single `read_log` straight after `NotifySocket::wait_for`
/// can therefore return a log missing exactly the line under test — measured at
/// 14/80 runs on a saturated host. Poll for the lines; never snapshot once.
pub fn wait_for_log(
    dir: &TestDir,
    budget: Duration,
    mut ready: impl FnMut(&str) -> bool,
) -> String {
    let deadline = Instant::now() + budget;
    loop {
        let log = read_log(dir);
        if ready(&log) || Instant::now() >= deadline {
            return log;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Send SIGTERM to a child and wait for its exit code.
pub fn sigterm_wait(child: &mut Child, budget: Duration) -> Option<i32> {
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    wait_with_timeout(child, budget)
}

pub fn wait_with_timeout(child: &mut Child, budget: Duration) -> Option<i32> {
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// A blocking JSON-RPC/NDJSON client over `control.sock`. A reader thread splits
/// inbound lines into replies (matched by id) and events (collected in order).
const RPC_TIMEOUT: Duration = Duration::from_secs(10);

pub struct IpcClient {
    write: UnixStream,
    inbox: Arc<RpcInbox>,
    next_id: i64,
}

#[derive(Default)]
struct RpcInbox {
    state: Mutex<RpcState>,
    received: Condvar,
}

#[derive(Default)]
struct RpcState {
    replies: Vec<Value>,
    events: Vec<Value>,
    closed: bool,
}

impl Drop for IpcClient {
    fn drop(&mut self) {
        // Wake the reader even if the engine keeps accepting other clients.
        if let Err(e) = self.write.shutdown(Shutdown::Both) {
            eprintln!("close IPC client: {e}");
        }
    }
}

impl IpcClient {
    pub fn connect(path: &Path, budget: Duration) -> std::io::Result<Self> {
        let deadline = Instant::now() + budget;
        let stream = loop {
            match UnixStream::connect(path) {
                Ok(s) => break s,
                Err(e) => {
                    if Instant::now() >= deadline {
                        return Err(e);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        };
        Self::from_stream(stream)
    }

    /// The listener is already bound when the engine signals READY.
    pub fn connect_ready(path: &Path) -> std::io::Result<Self> {
        Self::from_stream(UnixStream::connect(path)?)
    }

    fn from_stream(stream: UnixStream) -> std::io::Result<Self> {
        stream.set_write_timeout(Some(RPC_TIMEOUT))?;
        let read_half = stream.try_clone()?;
        let inbox = Arc::new(RpcInbox::default());
        let reader_inbox = Arc::clone(&inbox);
        thread::spawn(move || {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(msg) = serde_json::from_str::<Value>(line.trim()) {
                            let mut s = reader_inbox.state.lock().expect("lock IPC inbox");
                            if msg.get("method").and_then(Value::as_str) == Some("event") {
                                if let Some(p) = msg.get("params") {
                                    s.events.push(p.clone());
                                }
                            } else {
                                s.replies.push(msg);
                            }
                            reader_inbox.received.notify_one();
                        }
                    }
                }
            }
            reader_inbox.state.lock().expect("close IPC inbox").closed = true;
            reader_inbox.received.notify_one();
        });
        Ok(Self {
            write: stream,
            inbox,
            next_id: 0,
        })
    }

    /// Send a request and block for its reply (matched by id).
    pub fn call(&mut self, method: &str, params: Option<Value>) -> Value {
        let id = self.send(method, params);
        self.reply(id, method)
    }

    /// Queue an RPC without waiting for its reply.
    pub fn send(&mut self, method: &str, params: Option<Value>) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        let mut req = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(p) = params {
            req["params"] = p;
        }
        let line = format!("{req}\n");
        self.write
            .write_all(line.as_bytes())
            .expect("write request");
        self.write.flush().expect("flush request");
        id
    }

    pub fn reply(&self, id: i64, method: &str) -> Value {
        let matches = |r: &Value| r.get("id").and_then(Value::as_i64) == Some(id);
        let mut state = self.wait_inbox(RPC_TIMEOUT, |s| s.replies.iter().any(matches));
        let index = state.replies.iter().position(matches).unwrap_or_else(|| {
            panic!(
                "no reply to {method} (id={id}) within {RPC_TIMEOUT:?}; peer closed={}",
                state.closed
            )
        });
        state.replies.swap_remove(index)
    }

    pub fn wait_event(&self, budget: Duration, matches: impl Fn(&Value) -> bool) -> bool {
        self.wait_inbox(budget, |s| s.events.iter().any(&matches))
            .events
            .iter()
            .any(matches)
    }

    fn wait_inbox(
        &self,
        budget: Duration,
        ready: impl Fn(&RpcState) -> bool,
    ) -> MutexGuard<'_, RpcState> {
        let state = self.inbox.state.lock().expect("lock IPC inbox");
        self.inbox
            .received
            .wait_timeout_while(state, budget, |s| !s.closed && !ready(s))
            .expect("wait for IPC inbox")
            .0
    }

    pub fn hello(&mut self) -> Value {
        self.call(
            "hello",
            Some(json!({"protocol": "cerastream-ipc/1", "client": "e2e/1"})),
        )
    }

    pub fn subscribe(&mut self) -> Value {
        self.call("subscribe-events", None)
    }

    /// A snapshot of the event `type` strings observed so far, in order.
    pub fn event_types(&self) -> Vec<String> {
        self.inbox
            .state
            .lock()
            .unwrap()
            .events
            .iter()
            .filter_map(|e| e.get("type").and_then(Value::as_str).map(String::from))
            .collect()
    }

    pub fn events(&self) -> Vec<Value> {
        self.inbox.state.lock().unwrap().events.clone()
    }
}

/// ffprobe the received file: returns `(clean, summary)`. `clean` requires a zero
/// exit, empty stderr (`-v error` prints only decode errors), and a video stream.
pub fn ffprobe_clean(path: &Path) -> (bool, String) {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output();
    let Ok(out) = out else {
        return (false, "ffprobe not runnable".to_string());
    };
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let has_video = stdout.contains("codec_type=video");
    let clean = out.status.success() && stderr.trim().is_empty() && has_video;
    let summary = format!(
        "exit={:?} stderr_empty={} has_video={}\n{}",
        out.status.code(),
        stderr.trim().is_empty(),
        has_video,
        stdout.trim()
    );
    (clean, summary)
}

/// A tolerant decode check for a reassembled store-and-forward stream: returns
/// `(decodes, summary)`. Unlike [`ffprobe_clean`] this does NOT require empty
/// stderr — a stream stitched across an outage carries a (properly marked)
/// discontinuity at the seam, and ffprobe may note the continuity/PTS jump at
/// `error` level without the stream being undecodable. `decodes` therefore
/// requires a zero exit, a video stream, and the absence of any *fatal* marker
/// (corruption / invalid data / "no frame"), while continuity-counter notices are
/// tolerated. Used as the secondary check; the discontinuity proof is byte-level.
pub fn ffprobe_decodes(path: &Path) -> (bool, String) {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output();
    let Ok(out) = out else {
        return (false, "ffprobe not runnable".to_string());
    };
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let has_video = stdout.contains("codec_type=video");
    let lower = stderr.to_lowercase();
    const FATAL: [&str; 4] = [
        "invalid data",
        "could not find codec",
        "corrupt",
        "no frame",
    ];
    let fatal = FATAL.iter().find(|m| lower.contains(**m));
    let decodes = out.status.success() && has_video && fatal.is_none();
    let summary = format!(
        "exit={:?} has_video={} fatal={:?}\n{}",
        out.status.code(),
        has_video,
        fatal,
        stdout.trim()
    );
    (decodes, summary)
}

pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// The first `gap_ms=<f>` value the engine logged for a manual switch.
pub fn switch_gap_ms(dir: &TestDir) -> Option<f64> {
    let log = read_log(dir);
    for line in log.lines() {
        if let Some(idx) = line.find("gap_ms=") {
            let rest = &line[idx + "gap_ms=".len()..];
            let num: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
                .collect();
            if let Ok(v) = num.parse::<f64>() {
                return Some(v);
            }
        }
    }
    None
}

/// Drain a child's stderr (for diagnostics on failure paths that pipe stderr).
pub fn drain_stderr(child: &mut Child) -> String {
    let mut s = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut s);
    }
    s
}
