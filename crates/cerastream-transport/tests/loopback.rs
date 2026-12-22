//! End-to-end loopback evidence test (`#[ignore]`, external tools).
//!
//! Streams a real 60 s MPEG-TS through [`SrtTransport`] into `srt-live-transmit`
//! over loopback, runs the 20 ms stats loop concurrently, and proves both
//! Task-24 outcomes: the captured TS is ffprobe-clean, and the stats cadence p99
//! stays <= 25 ms (the ADR-0001 / PoC-B invariant). Requires `ffmpeg`, `ffprobe`,
//! and `srt-live-transmit` on `PATH`; run explicitly:
//!
//! ```text
//! cargo test -p cerastream-transport --test loopback -- --ignored --nocapture
//! ```

use std::fs::File;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_testkit::skip;
use cerastream_transport::{SrtTransport, Transport, TransportConfig};

fn have(tool: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {tool}"))
        .stdout(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn ephemeral_udp_port() -> u16 {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral udp");
    sock.local_addr().unwrap().port()
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn generate_ts(path: &Path, seconds: u32) {
    let status = Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-f", "lavfi", "-i"])
        .arg(format!("testsrc2=size=1280x720:rate=30:duration={seconds}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=1000:duration={seconds}"))
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-b:v", "3000k"])
        .args(["-c:a", "aac", "-b:a", "128k"])
        .args(["-t", &seconds.to_string(), "-f", "mpegts"])
        .arg(path)
        .status()
        .expect("spawn ffmpeg");
    assert!(status.success(), "ffmpeg failed to generate the source TS");
}

fn start_receiver(port: u16, out: &Path) -> Child {
    let file = File::create(out).expect("create capture file");
    Command::new("srt-live-transmit")
        .arg(format!("srt://:{port}?mode=listener&latency=2000"))
        .arg("file://con")
        .stdout(Stdio::from(file))
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn srt-live-transmit")
}

fn connect_with_retry(tx: &dyn Transport, cfg: &TransportConfig) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match tx.start(cfg) {
            Ok(()) => return,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => panic!("could not connect to srt-live-transmit within 10s: {e}"),
        }
    }
}

fn ffprobe_clean(path: &Path) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,codec_type",
        ])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(path)
        .output()
        .expect("spawn ffprobe");
    assert!(
        probe.status.success() && probe.stderr.is_empty(),
        "ffprobe reported errors: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let streams = String::from_utf8_lossy(&probe.stdout);
    assert!(
        streams.contains("h264"),
        "expected an h264 stream, got:\n{streams}"
    );

    let decode = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg decode");
    assert!(
        decode.status.success() && decode.stderr.is_empty(),
        "ffmpeg full-decode reported errors:\n{}",
        String::from_utf8_lossy(&decode.stderr)
    );
}

#[test]
// Ignored: requires external tools (ffmpeg, ffprobe, srt-live-transmit) and
// performs a 60-second end-to-end loopback test. Run explicitly for evidence
// collection: cargo test -p cerastream-transport --test loopback -- --ignored --nocapture
#[ignore = "needs ffmpeg/ffprobe/srt-live-transmit; run explicitly for evidence"]
fn srt_live_transmit_60s_ffprobe_clean_and_cadence() {
    for tool in ["ffmpeg", "ffprobe", "srt-live-transmit"] {
        if !have(tool) {
            skip!("`{tool}` not on PATH");
            return;
        }
    }

    let work =
        std::env::temp_dir().join(format!("cerastream-task24-loopback-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let src: PathBuf = work.join("in.ts");
    let out: PathBuf = work.join("out.ts");

    let seconds = 60u32;
    generate_ts(&src, seconds);
    let data = std::fs::read(&src).expect("read source TS");

    let port = ephemeral_udp_port();
    let mut receiver = start_receiver(port, &out);
    std::thread::sleep(Duration::from_millis(800)); // let the listener bind

    let tx: Arc<dyn Transport> =
        Arc::new(SrtTransport::srtla_feed().expect("reaper thread must spawn"));
    let cfg = TransportConfig::loopback(port).with_latency_ms(2000);
    connect_with_retry(tx.as_ref(), &cfg);

    // Stats loop on its own thread, 20 ms absolute deadline, for the stream's life.
    let stop = Arc::new(AtomicBool::new(false));
    let tx_stats = Arc::clone(&tx);
    let stop_stats = Arc::clone(&stop);
    let stats_thread = std::thread::spawn(move || {
        let mut intervals = Vec::new();
        let mut populated = 0usize;
        let mut last = Instant::now();
        let mut next = last + Duration::from_millis(20);
        while !stop_stats.load(Ordering::Relaxed) {
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            let wake = Instant::now();
            intervals.push((wake - last).as_secs_f64() * 1000.0);
            last = wake;
            if let Ok(s) = tx_stats.stats() {
                if s.send_buf_pkts.is_some() {
                    populated += 1;
                }
            }
            next += Duration::from_millis(20);
        }
        (intervals, populated)
    });

    // Real-time-paced send: chunk i targets `start + (i/N) * 60s`.
    let chunks: Vec<&[u8]> = data.chunks(cfg.payload_size).collect();
    let n = chunks.len();
    let start = Instant::now();
    let stream = Duration::from_secs(u64::from(seconds));
    for (i, chunk) in chunks.iter().enumerate() {
        tx.send(chunk).expect("srt_send over loopback");
        let target = start + stream.mul_f64(i as f64 / n as f64);
        let now = Instant::now();
        if target > now {
            std::thread::sleep(target - now);
        }
    }

    // Clean teardown (the PoC's truncated-tail caveat): hold one TSBPD latency
    // interval so the in-flight tail is delivered, stop the stats loop, then
    // close the SRT connection so srt-live-transmit sees EOF and exits on its
    // own — flushing its captured file. A SIGKILL here would drop the buffered
    // tail and corrupt the last GOP, so only force-kill if it overstays.
    std::thread::sleep(Duration::from_millis(2500));
    stop.store(true, Ordering::Relaxed);
    let (mut intervals, populated) = stats_thread.join().unwrap();
    tx.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match receiver.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => {
                let _ = receiver.kill();
                let _ = receiver.wait();
                break;
            }
        }
    }

    assert!(populated > 0, "stats loop never read live counters");
    intervals.remove(0);
    intervals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = percentile(&intervals, 50.0);
    let p99 = percentile(&intervals, 99.0);
    let max = intervals.last().copied().unwrap();
    let over = intervals.iter().filter(|&&v| v > 25.0).count();
    println!(
        "60s loopback stats loop: n={} p50={p50:.3}ms p99={p99:.3}ms max={max:.3}ms >25ms={over}",
        intervals.len()
    );

    ffprobe_clean(&out);
    assert!(
        p99 <= 25.0,
        "cadence p99 {p99:.3} ms exceeds the 25 ms gate"
    );

    let _ = std::fs::remove_dir_all(&work);
}
