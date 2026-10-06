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
//!
//! The deliberate pre-/post-roll settle windows soak full in release CI and are
//! trimmed in PR CI via `CERASTREAM_E2E_SECS` (`common::soak_settle`; see docs/agents/soak-gating-pr-fast-vs-release-full.md
//! "Soak gating"). The `wait_until` budgets are safety ceilings that return early,
//! so they are never gated — coverage is identical in both modes.

mod common;

// The crate is a bin (no library surface), so the sustained-outage stress test
// (`spool_sustained_outage_drop_oldest_bounded_drain`) drives the REAL ring by
// including its source directly. `dead_code` is allowed because the binary exercises
// every spool entry point but this hermetic test touches only a subset.
#[path = "../src/spool/mod.rs"]
#[allow(dead_code)]
mod spool;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::liveness::{FrameLiveness, DEFAULT_STALL_MS};
use common::*;
use serde_json::json;
use spool::{DiskSpool, DrainStep, FreeSpaceProbe, SpoolBudget, WriteOutcome, SEGMENT_BYTES};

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
    // Pre-roll for a real leading segment — a deliberate soak window, so it is
    // gated full/release vs short/PR via CERASTREAM_E2E_SECS (`soak_settle`).
    std::thread::sleep(soak_settle(Duration::from_secs(2)));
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
    // Post-roll so the drain finishes and live pass-through resumes cleanly — a
    // deliberate soak window, gated full/release vs short/PR (`soak_settle`).
    std::thread::sleep(soak_settle(Duration::from_secs(3)));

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
    eprintln!(
        "  soak settle        : pre {:?} / post {:?} (CERASTREAM_E2E_SECS gating)",
        soak_settle(Duration::from_secs(2)),
        soak_settle(Duration::from_secs(3))
    );
    eprintln!("  pre-outage capture : {pre_len} bytes");
    eprintln!("  spilled to /data   : {spilled} bytes (ring engaged)");
    eprintln!("  drained capture    : {} bytes", post_bytes.len());
    eprintln!("  discontinuity bit  : set on exactly packet index 0 (byte-level)");
    eprintln!("  reassembled ffprobe: {summary}");
}

// ===================================================================
// Sustained-outage spool stress test (Task 14)
// ===================================================================
//
// Where the test above proves ONE transient outage end to end (real SRT, real
// drain, ffprobe-clean), this one hammers the disk-backed ring through a
// 60-second all-links-down outage with continuous frame production — the case
// where drop-oldest, watchdog liveness, and the bounded drain all matter at once.
//
// It is hermetic and deterministic: it drives the REAL `DiskSpool`
// (`#[path]`-included above, the same ring the engine wires at `egress_chunk` /
// `drain_tick`) and the REAL `cerastream_core::FrameLiveness` (the same tracker
// the watchdog gate reads), with a synthetic clock — no SRT, no ffprobe, no wall
// clock. The engine's `egress_chunk`/`drain_tick` orchestration around these two
// primitives is covered by the unit tests in `src/engine.rs`; here the subject is
// the ring + liveness contract under a sustained backlog. The drain batching
// (`DRAIN_BATCH_CHUNKS`) and the first-packet discontinuity rewrite are mirrored
// from `src/engine.rs` so the iteration bound and replay seam are asserted exactly.

/// `adaptation_field_control == 0b11` — adaptation field followed by payload.
const TS_AFC_ADAPTATION_PLUS_PAYLOAD: u8 = 0x30;

/// Chunks replayed per `drain_tick` call — mirrors `engine::DRAIN_BATCH_CHUNKS`.
const DRAIN_BATCH_CHUNKS: usize = 256;

/// Set the adaptation-field `discontinuity_indicator` on one 188-byte TS packet by
/// rewriting its bytes (ISO/IEC 13818-1: byte 3 AFC bits, adaptation-field flags
/// bit 7) — a faithful copy of `engine::set_discontinuity_indicator`, so the replay
/// seam this test verifies is produced exactly as production produces it. A
/// payload-only packet grows an adaptation field in place by shifting the payload
/// right two bytes; the result is read back by [`discontinuous_packet_indices`].
fn set_discontinuity_indicator(packet: &mut [u8; TS_PACKET_LEN]) {
    if packet[0] != TS_SYNC_BYTE {
        return;
    }
    match (packet[3] & TS_AFC_MASK) >> 4 {
        0b00 => {}
        0b01 => {
            packet.copy_within(4..TS_PACKET_LEN - 2, 6);
            packet[3] = (packet[3] & !TS_AFC_MASK) | TS_AFC_ADAPTATION_PLUS_PAYLOAD;
            packet[4] = 1;
            packet[5] = TS_DISCONTINUITY_BIT;
        }
        _ => {
            if packet[4] == 0 {
                packet.copy_within(5..TS_PACKET_LEN - 1, 6);
                packet[4] = 1;
                packet[5] = TS_DISCONTINUITY_BIT;
            } else {
                packet[5] |= TS_DISCONTINUITY_BIT;
            }
        }
    }
}

/// Mark the first TS packet of a drained chunk discontinuous (mirrors
/// `engine::mark_chunk_discontinuous`).
fn mark_chunk_discontinuous(chunk: &mut [u8]) {
    if let Some(head) = chunk.get_mut(..TS_PACKET_LEN) {
        if let Ok(packet) = <&mut [u8; TS_PACKET_LEN]>::try_from(head) {
            set_discontinuity_indicator(packet);
        }
    }
}

/// One encoded MPEG-TS chunk modelled as 7 payload-only TS packets (1316 B, the
/// SRT payload mpegtsmux emits), each TS-aligned so [`discontinuous_packet_indices`]
/// can scan the replayed stream. A little-endian sequence id is stamped into the
/// first packet's payload so a drained chunk can be matched back to the byte-exact
/// chunk that produced it (proving FIFO order and a contiguous retained suffix).
fn build_ts_chunk(seq: u32) -> Vec<u8> {
    const PACKETS_PER_CHUNK: usize = 7;
    let mut chunk = vec![0u8; PACKETS_PER_CHUNK * TS_PACKET_LEN];
    for p in 0..PACKETS_PER_CHUNK {
        let off = p * TS_PACKET_LEN;
        chunk[off] = TS_SYNC_BYTE;
        chunk[off + 2] = 0x11;
        // AFC 0b01 (payload only) + per-packet continuity counter in the low nibble.
        chunk[off + 3] = 0x10 | (p as u8 & 0x0f);
    }
    chunk[4..8].copy_from_slice(&seq.to_le_bytes());
    chunk
}

#[test]
fn spool_sustained_outage_drop_oldest_bounded_drain() {
    let dir = TestDir::new("snf-stress");
    let spool_dir = dir.join("spool");

    // A 60 s outage of continuous 6 Mbps production: 6_000_000 / 8 B/s × 60 s worth
    // of 1316 B chunks. The 8 MiB budget (> 2× the 4 MiB segment) is far smaller than
    // the ~45 MiB produced, so the ring MUST shed whole oldest segments to stay bounded.
    const BITRATE_BPS: u64 = 6_000_000;
    const OUTAGE_SECS: u64 = 60;
    const OUTAGE_MS: u64 = OUTAGE_SECS * 1000;
    const SPOOL_BUDGET_BYTES: u64 = 8 * 1024 * 1024;
    let chunk_bytes = build_ts_chunk(0).len() as u64;
    let n: u32 = ((BITRATE_BPS / 8 * OUTAGE_SECS).div_ceil(chunk_bytes)) as u32;

    // statvfs is stubbed huge so the effective budget is the 8 MiB cap, not free space.
    let free: FreeSpaceProbe = Arc::new(|_: &Path| Ok(1u64 << 40));
    let spool = DiskSpool::with_free_space_probe(
        spool_dir.clone(),
        SpoolBudget {
            max_bytes: SPOOL_BUDGET_BYTES,
            data_reserve_bytes: 0,
        },
        free,
    )
    .expect("open spool ring");

    // All links are down for the whole outage: the ring engages and every encoded
    // chunk is diverted to disk (the `egress_chunk` engaged path).
    spool.set_engaged(true);
    let liveness = FrameLiveness::new(DEFAULT_STALL_MS, 0);

    let bound = SPOOL_BUDGET_BYTES + SEGMENT_BYTES;
    for i in 0..n {
        let t_ms = u64::from(i) * OUTAGE_MS / u64::from(n);
        // The watchdog reads liveness BEFORE this chunk's tick: the gap since the
        // previous spooled chunk must stay inside the stall window the entire outage,
        // i.e. a liveness tick on every spooled chunk keeps the ping flowing.
        if i > 0 {
            assert!(
                liveness.advancing_at(t_ms),
                "watchdog must stay healthy while buffering (chunk {i}/{n}, t={t_ms}ms)"
            );
        }

        let outcome = spool
            .try_spool(&build_ts_chunk(i))
            .expect("spool write")
            .expect("ring is engaged so the chunk is taken");
        assert_eq!(
            outcome,
            WriteOutcome::Accepted,
            "a sub-budget chunk is always accepted (drop-oldest frees room, never blocks)"
        );
        // Mirror `egress_chunk`: a spooled chunk records a frame-liveness tick.
        liveness.record(t_ms);

        assert!(
            spool.spooled_bytes() <= bound,
            "ring exceeded its budget at chunk {i}/{n}: {} > {bound} (drop-oldest broken)",
            spool.spooled_bytes()
        );
    }

    let produced_bytes = u64::from(n) * chunk_bytes;
    let last_t = u64::from(n - 1) * OUTAGE_MS / u64::from(n);

    // Property 1 — a frame-liveness tick was recorded on EVERY spooled chunk.
    assert_eq!(
        liveness.count(),
        u64::from(n),
        "one liveness tick per spooled chunk"
    );
    // Property 2 — the ring stayed bounded yet clearly shed the oldest backlog.
    assert!(
        spool.spooled_bytes() <= bound,
        "ring within budget after outage"
    );
    assert!(
        spool.spooled_bytes() < produced_bytes,
        "drop-oldest evicted backlog: {} resident of {produced_bytes} produced",
        spool.spooled_bytes()
    );
    // Property 3 — only a TRUE encode stall (no tick past the window) withholds the ping.
    assert!(
        !liveness.advancing_at(last_t + DEFAULT_STALL_MS + 1),
        "a real frame stall (no spooled chunk for a full window) must withhold the ping"
    );

    // Reconnect: replay the engaged ring in bounded `DRAIN_BATCH_CHUNKS` batches,
    // one per simulated run-loop iteration, marking exactly the first replayed packet
    // discontinuous (the `drain_tick` contract). Count iterations to bound the flush.
    let mut drained: Vec<Vec<u8>> = Vec::new();
    let mut iterations = 0usize;
    let mut first_packet = true;
    'drain: loop {
        iterations += 1;
        assert!(iterations < 100_000, "drain failed to converge");
        for _ in 0..DRAIN_BATCH_CHUNKS {
            match spool.drain_next().expect("drain read") {
                DrainStep::Chunk(mut chunk) => {
                    if first_packet {
                        mark_chunk_discontinuous(&mut chunk);
                        first_packet = false;
                    }
                    drained.push(chunk);
                }
                DrainStep::Done => break 'drain,
            }
        }
    }

    let k = drained.len();
    assert!(
        !spool.is_engaged(),
        "the catch-up drain disengaged the ring atomically"
    );
    // `drain_next` reports `Done` once it catches the live writer, leaving only the
    // fully-read active tail segment on disk (the live writer owns it) — so the
    // residue is bounded by one segment, never the whole backlog.
    assert!(
        spool.spooled_bytes() <= SEGMENT_BYTES,
        "after catch-up only the active tail segment remains: {} > {SEGMENT_BYTES}",
        spool.spooled_bytes()
    );

    // Property 4 — the drain disengaged within ceil(spooled_chunks / 256) + 2 iterations.
    let max_iters = k.div_ceil(DRAIN_BATCH_CHUNKS) + 2;
    assert!(
        iterations <= max_iters,
        "bounded drain took {iterations} iterations, budget is {max_iters} (k={k})"
    );

    // Property 5 — replayed bytes are buffer-identical, in FIFO order, with EXACTLY
    // one discontinuity-marked first packet; drop-oldest shed only the oldest chunks.
    assert!(
        k > 0 && (k as u32) < n,
        "drop-oldest retained a proper suffix: {k} of {n} chunks"
    );
    let mut replayed = Vec::with_capacity(k * (chunk_bytes as usize));
    for chunk in &drained {
        replayed.extend_from_slice(chunk);
    }
    assert_eq!(
        discontinuous_packet_indices(&replayed),
        vec![0],
        "exactly one discontinuity-marked packet, on the replay head"
    );
    // The marked head shifted its payload right two bytes, so its seq id now sits at
    // [6..10]; every later chunk is byte-identical to the chunk that produced it.
    let head_seq = u32::from_le_bytes(drained[0][6..10].try_into().unwrap());
    for (i, chunk) in drained.iter().enumerate().skip(1) {
        let seq = head_seq + i as u32;
        assert_eq!(
            chunk,
            &build_ts_chunk(seq),
            "replayed chunk {i} byte-identical and in FIFO order (seq {seq})"
        );
    }
    assert_eq!(
        head_seq + (k as u32 - 1),
        n - 1,
        "the freshest produced chunk is always retained (drop-oldest sheds only the oldest)"
    );

    let _ = std::fs::remove_dir_all(&spool_dir);

    eprintln!("sustained-outage spool stress PASS (Task 14)");
    eprintln!("  produced           : {n} chunks ({produced_bytes} bytes, 60 s @ 6 Mbps)");
    eprintln!("  resident at peak   : <= {bound} bytes (8 MiB budget + 4 MiB segment)");
    eprintln!(
        "  liveness ticks     : {} (one per spooled chunk)",
        liveness.count()
    );
    eprintln!("  retained / drained : {k} chunks (oldest evicted)");
    eprintln!("  drain iterations   : {iterations} (bound ceil({k}/256)+2 = {max_iters})");
    eprintln!("  discontinuity      : set on exactly the first replayed packet");
}
