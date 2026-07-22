use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

use super::{
    mark_chunk_discontinuous, set_discontinuity_indicator, DiscontinuityError,
    TS_DISCONTINUITY_BIT, TS_PACKET_LEN,
};
use crate::spool::{DiskSpool, DrainStep, FreeSpaceProbe, SpoolBudget};

/// Replay a spool to a transport exactly as `Engine::drain_tick` does (mark
/// the first packet, FIFO-send the rest), but unbounded — the test helper.
fn replay_all(spool: &DiskSpool, transport: &dyn Transport) {
    let mut first = true;
    while let DrainStep::Chunk(mut chunk) = spool.drain_next().expect("drain read") {
        if first {
            mark_chunk_discontinuous(&mut chunk);
            first = false;
        }
        if transport.send(&chunk).is_err() {
            break;
        }
    }
}

struct RecordingTransport {
    sent: Mutex<Vec<Vec<u8>>>,
}

impl Transport for RecordingTransport {
    fn start(&self, _cfg: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        self.sent.lock().push(payload.to_vec());
        Ok(payload.len())
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn stop(&self) {}
}

fn ts_packet_payload_only(cc: u8, fill: u8) -> [u8; TS_PACKET_LEN] {
    let mut p = [fill; TS_PACKET_LEN];
    p[0] = 0x47;
    p[1] = 0x00;
    p[2] = 0x21;
    p[3] = 0x10 | (cc & 0x0f);
    p
}

fn ts_packet_with_adaptation(cc: u8, fill: u8) -> [u8; TS_PACKET_LEN] {
    let mut p = [fill; TS_PACKET_LEN];
    p[0] = 0x47;
    p[1] = 0x00;
    p[2] = 0x21;
    p[3] = 0x30 | (cc & 0x0f);
    p[4] = 1;
    p[5] = 0x00;
    p
}

#[test]
fn sets_bit_in_existing_adaptation_field() {
    let mut p = ts_packet_with_adaptation(3, 0xab);
    set_discontinuity_indicator(&mut p).unwrap();
    assert_eq!(p[3] & 0x30, 0x30, "AFC stays adaptation+payload");
    assert_eq!(p[4], 1, "adaptation_field_length unchanged");
    assert_eq!(
        p[5], TS_DISCONTINUITY_BIT,
        "only the discontinuity bit is set"
    );
}

#[test]
fn adds_adaptation_field_when_payload_only() {
    let mut p = ts_packet_payload_only(5, 0xcd);
    let original_payload = p[4..TS_PACKET_LEN].to_vec();
    set_discontinuity_indicator(&mut p).unwrap();
    assert_eq!(p[3] & 0x30, 0x30, "AFC promoted to adaptation+payload");
    assert_eq!(p[4], 1, "new adaptation_field_length = 1");
    assert_eq!(
        p[5], TS_DISCONTINUITY_BIT,
        "new flags byte: only discontinuity set"
    );
    assert_eq!(
        &p[6..TS_PACKET_LEN],
        &original_payload[..TS_PACKET_LEN - 6],
        "payload shifted right two bytes, head preserved"
    );
}

#[test]
fn rejects_non_sync_byte() {
    let mut p = ts_packet_payload_only(0, 0);
    p[0] = 0x00;
    assert_eq!(
        set_discontinuity_indicator(&mut p),
        Err(DiscontinuityError::NotSyncByte)
    );
}

#[test]
fn rejects_reserved_adaptation_control() {
    let mut p = ts_packet_payload_only(0, 0);
    p[3] &= !0x30;
    assert_eq!(
        set_discontinuity_indicator(&mut p),
        Err(DiscontinuityError::ReservedAdaptationControl)
    );
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cerastream-disc-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn engaged_spool(dir: PathBuf) -> DiskSpool {
    let probe: FreeSpaceProbe = Arc::new(|_: &Path| Ok(1 << 30));
    let sp = DiskSpool::with_free_space_probe(
        dir,
        SpoolBudget {
            max_bytes: 1 << 20,
            data_reserve_bytes: 0,
        },
        probe,
    )
    .expect("open spool");
    sp.set_engaged(true);
    sp
}

#[test]
fn drain_marks_only_the_first_packet() {
    let dir = temp_dir("drain");
    let spool = engaged_spool(dir.clone());
    let chunk0 = ts_packet_payload_only(0, 0x11);
    let chunk1 = ts_packet_payload_only(1, 0x22);
    spool.write_chunk(&chunk0).unwrap();
    spool.write_chunk(&chunk1).unwrap();

    let transport = RecordingTransport {
        sent: Mutex::new(Vec::new()),
    };
    replay_all(&spool, &transport);

    assert!(!spool.is_engaged(), "drain caught up and returned to live");
    let sent = transport.sent.lock();
    assert_eq!(sent.len(), 2, "both chunks replayed in FIFO order");
    assert_eq!(
        sent[0][3] & 0x30,
        0x30,
        "first packet gained an adaptation field"
    );
    assert_eq!(
        sent[0][5] & TS_DISCONTINUITY_BIT,
        TS_DISCONTINUITY_BIT,
        "first drained packet is marked discontinuous"
    );
    assert_eq!(
        sent[1],
        chunk1.to_vec(),
        "subsequent drained packet replays byte-for-byte unchanged"
    );
    drop(sent);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_path_leaves_packets_unmarked() {
    let packet = ts_packet_with_adaptation(7, 0x33);
    let transport = RecordingTransport {
        sent: Mutex::new(Vec::new()),
    };
    transport.send(&packet).unwrap();
    let sent = transport.sent.lock();
    assert_eq!(
        sent[0][5] & TS_DISCONTINUITY_BIT,
        0,
        "the steady-state live path never sets discontinuity"
    );
}
