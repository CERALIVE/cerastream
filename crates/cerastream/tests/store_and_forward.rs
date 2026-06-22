//! Store-and-forward outage-recovery test (Task 33).
//!
//! Exercises the full disk-backed spool cycle end to end on the generic (x264enc)
//! software-encode path — NOT hardware-gated:
//!
//!   1. stream real SRT into an `srt-live-transmit` listener (captures the
//!      pre-outage segment);
//!   2. kill the receiver mid-stream — every egress link is down, so the appsink's
//!      `transport.send` fails, the ring **engages**, and encoded MPEG-TS chunks
//!      spill to `/data` (here a tempdir) instead of being dropped;
//!   3. restore a fresh receiver on the SAME port — the in-process reconnect
//!      (`reconnect_tick`) reconnects and opens a drain session;
//!   4. the bounded `drain_tick` replays the buffered ring FIFO to the new
//!      receiver (captures the post-outage segment), marking EXACTLY the first
//!      replayed TS packet discontinuous (Task 30), then resumes live pass-through.
//!
//! Two assertions prove the recovery:
//!
//!   * **Primary (deterministic, byte-level):** the post-outage capture is parsed
//!     as MPEG-TS and the adaptation-field `discontinuity_indicator` bit (ISO/IEC
//!     13818-1) is asserted set on the FIRST drained packet and on EXACTLY that one
//!     packet — read straight from the captured bytes, never from an ffprobe message
//!     or a GStreamer buffer flag. Neutering `mark_chunk_discontinuous` makes this
//!     red; removing the drain leaves the post-outage capture empty (the ring never
//!     replays), which the drain-happened assertion catches.
//!   * **Secondary:** the reassembled pre+post stream is `ffprobe`-clean (decodes
//!     with no fatal errors, a video stream is present).
//!
//! Requires `srt-live-transmit`, `ffprobe`, and the GStreamer x264/mpegts elements
//! — present on the dev/CI host and in the device image. Disk is bounded (a small
//! ring budget) and the spool dir is torn down at the end.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use serde_json::json;

/// One MPEG-TS transport packet (ISO/IEC 13818-1).
const TS_PACKET_LEN: usize = 188;
/// Sync byte that opens every TS packet.
const TS_SYNC_BYTE: u8 = 0x47;
/// `adaptation_field_control` occupies bits 5-4 of TS byte 3.
const TS_AFC_MASK: u8 = 0x30;
/// `discontinuity_indicator` is bit 7 of the adaptation-field flags byte.
const TS_DISCONTINUITY_BIT: u8 = 0x80;

/// Spool ring budget for the test: small but comfortably larger than a few seconds
/// of 6 Mbps so the outage backlog is buffered whole (no eviction) yet `/data`
/// stays bounded.
const SPOOL_MAX_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
const SPOOL_RESERVE_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB

/// Does this 188-byte TS packet carry an adaptation field whose
/// `discontinuity_indicator` bit is set? Reads the raw bytes per ISO/IEC 13818-1:
/// byte 3 AFC bits select adaptation-field presence; byte 4 is the
/// adaptation_field_length; byte 5 is the adaptation flags (bit 7 = discontinuity).
fn packet_is_discontinuous(pkt: &[u8]) -> bool {
    debug_assert_eq!(pkt.len(), TS_PACKET_LEN);
    if pkt[0] != TS_SYNC_BYTE {
        return false;
    }
    let afc = (pkt[3] & TS_AFC_MASK) >> 4;
    // 0b10 (adaptation only) / 0b11 (adaptation + payload) carry an adaptation
    // field at byte 4; a non-zero length means a flags byte is present at byte 5.
    let has_adaptation = afc == 0b10 || afc == 0b11;
    has_adaptation && pkt[4] >= 1 && (pkt[5] & TS_DISCONTINUITY_BIT) != 0
}

/// Indices (in 188-byte-packet units) of every TS packet in `data` whose
/// discontinuity bit is set. Re-syncs byte-by-byte if alignment is ever lost so a
/// stray non-`0x47` byte cannot mask a real marker.
fn discontinuous_packet_indices(data: &[u8]) -> Vec<usize> {
    let mut hits = Vec::new();
    let mut byte = 0usize;
    let mut pkt_index = 0usize;
    while byte + TS_PACKET_LEN <= data.len() {
        let pkt = &data[byte..byte + TS_PACKET_LEN];
        if pkt[0] == TS_SYNC_BYTE {
            if packet_is_discontinuous(pkt) {
                hits.push(pkt_index);
            }
            byte += TS_PACKET_LEN;
            pkt_index += 1;
        } else {
            byte += 1; // lost alignment — re-sync
        }
    }
    hits
}

/// Poll until `cond()` holds or `budget` elapses; returns whether it held.
fn wait_until(budget: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    cond()
}

/// Total bytes across the ring's `.seg` segment files under `dir`.
fn spool_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("seg"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

#[test]
fn store_and_forward_drop_spill_reconnect_drain_ffprobe_clean() {
    let dir = TestDir::new("snf");
    let spool_dir = dir.join("spool");
    let pre = dir.join("received_pre.ts"); // captured before the outage
    let post = dir.join("received_post.ts"); // captured after recovery (the drain)

    // SRT direct (default relay_protocol) into srt-live-transmit, with the spool
    // ring ENABLED and pointed at a bounded tempdir — never the real /data default.
    let config = dir.write_config(&format!(
        "[general]\nmin_bitrate = 500\nmax_bitrate = 6000\nbalancer = \"adaptive\"\n\n\
         [srt]\nlatency = 200\n\n\
         [spool]\nenabled = true\nmax_bytes = {SPOOL_MAX_BYTES}\n\
         data_reserve_bytes = {SPOOL_RESERVE_BYTES}\ndir = \"{}\"\n",
        spool_dir.display()
    ));

    // The caller reconnects to the SAME host:port from its stored transport cfg,
    // so the restored receiver MUST relisten on this one port (a fresh process on
    // a new port would never be found).
    let port = free_udp_port();

    // --- 1. Stream into the first receiver (pre-outage capture). ---
    let mut receiver = spawn_srt_receiver(port, &pre);
    std::thread::sleep(Duration::from_millis(700));

    let mut engine = spawn_engine(&dir, &config, None);
    let sock = control_socket(&dir);
    assert!(
        wait_for_path(&sock, Duration::from_secs(8)),
        "control.sock not created\n{}",
        read_log(&dir)
    );
    let mut client =
        IpcClient::connect(&sock, Duration::from_secs(5)).expect("connect control.sock");
    assert_eq!(
        client.hello()["result"]["protocol"],
        "cerastream-ipc/1",
        "hello handshake"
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

    assert!(
        wait_until(Duration::from_secs(12), || file_len(&pre) > 20_000),
        "pre-outage SRT egress never flowed\n{}",
        read_log(&dir)
    );
    // A short pre-roll so the reassembled stream has a real leading segment.
    std::thread::sleep(Duration::from_secs(2));
    let pre_len = file_len(&pre);

    // --- 2. Outage: kill the receiver. The caller's send fails, the ring engages
    //        and encoded chunks spill to /data instead of being dropped. ---
    let _ = receiver.kill();
    let _ = receiver.wait();

    assert!(
        wait_until(Duration::from_secs(30), || spool_bytes(&spool_dir) > 50_000),
        "ring never spilled to /data after the outage (spool engage broken)\n\
         spool_bytes={} log:\n{}",
        spool_bytes(&spool_dir),
        read_log(&dir)
    );
    let spilled = spool_bytes(&spool_dir);

    // --- 3. Restore the receiver on the SAME port (post-recovery capture). ---
    let mut receiver2 = spawn_srt_receiver(port, &post);

    // --- 4. Reconnect + drain: the buffered ring replays to the new receiver. ---
    assert!(
        wait_until(Duration::from_secs(45), || file_len(&post) > 20_000),
        "buffered media never drained to the restored receiver (drain broken)\n\
         post_len={} spool_bytes={} log:\n{}",
        file_len(&post),
        spool_bytes(&spool_dir),
        read_log(&dir)
    );
    // Post-roll so the drain finishes and live pass-through resumes cleanly.
    std::thread::sleep(Duration::from_secs(3));

    // --- Graceful teardown of the engine + receiver. ---
    let stopped = client.call("stop", None);
    assert_eq!(stopped["result"]["state"], "idle", "stop: {stopped}");
    let code = sigterm_wait(&mut engine, Duration::from_secs(10));
    assert_eq!(
        code,
        Some(0),
        "engine did not exit 0 on SIGTERM\n{}",
        read_log(&dir)
    );
    let _ = receiver2.kill();
    let _ = receiver2.wait();

    // ===================================================================
    // PRIMARY assertion (byte-level): the discontinuity_indicator bit is set on
    // EXACTLY the first drained packet of the post-recovery capture. The post
    // capture's byte 0 is the first thing sent on the reconnected link, which the
    // drain replays before any live chunk — i.e. the first drained packet.
    // ===================================================================
    let post_bytes = std::fs::read(&post).expect("read post-outage capture");
    assert!(
        post_bytes.len() >= TS_PACKET_LEN,
        "post-outage capture too short to hold a TS packet ({} bytes)",
        post_bytes.len()
    );
    assert_eq!(
        post_bytes[0], TS_SYNC_BYTE,
        "post-outage capture must begin TS-aligned (0x47); got 0x{:02x}",
        post_bytes[0]
    );
    assert!(
        packet_is_discontinuous(&post_bytes[..TS_PACKET_LEN]),
        "FIRST drained packet must carry the adaptation-field discontinuity_indicator \
         bit — afc_byte=0x{:02x} af_len={} flags=0x{:02x}",
        post_bytes[3],
        post_bytes[4],
        post_bytes.get(5).copied().unwrap_or(0)
    );
    let disc = discontinuous_packet_indices(&post_bytes);
    assert_eq!(
        disc,
        vec![0],
        "the discontinuity bit must be set on EXACTLY the first drained packet — \
         found markers at packet indices {disc:?}"
    );

    // ===================================================================
    // SECONDARY assertion: the reassembled pre + post stream decodes with no fatal
    // ffprobe errors and exposes a video stream. The marked seam lets the demuxer
    // reset across the store-and-forward gap.
    // ===================================================================
    let reassembled = dir.join("reassembled.ts");
    let mut joined = std::fs::read(&pre).expect("read pre-outage capture");
    joined.extend_from_slice(&post_bytes);
    std::fs::write(&reassembled, &joined).expect("write reassembled stream");
    let (decodes, summary) = ffprobe_decodes(&reassembled);
    assert!(
        decodes,
        "reassembled store-and-forward stream did not decode clean:\n{summary}"
    );

    // --- Bounded disk + clean teardown: drop the spool dir and confirm it is gone
    //     (TestDir::drop also reaps the parent tempdir). ---
    let _ = std::fs::remove_dir_all(&spool_dir);
    assert!(
        !spool_dir.exists(),
        "spool dir must be removed on teardown: {}",
        spool_dir.display()
    );

    eprintln!("store-and-forward PASS (Task 33)");
    eprintln!("  pre-outage capture : {pre_len} bytes");
    eprintln!("  spilled to /data   : {spilled} bytes (ring engaged)");
    eprintln!("  drained capture    : {} bytes", post_bytes.len());
    eprintln!("  discontinuity bit  : set on exactly packet index 0 (byte-level)");
    eprintln!("  reassembled ffprobe: {summary}");
}
