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
    while let DrainStep::Chunk(mut chunk, gap) = spool.drain_next().expect("drain read") {
        if first || gap {
            if let Some(marker) = mark_chunk_discontinuous(&mut chunk) {
                assert_eq!(transport.send(&marker), Ok(TS_PACKET_LEN));
            }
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
fn discontinuity_preserves_every_payload_byte_and_per_pid_counters() {
    for (cc, previous, zero_length) in [(0, 15, false), (9, 8, true), (15, 14, false)] {
        let mut head = ts_packet_payload_only(cc, 0);
        head[1] = 0x55; // PID 0x1521 with payload-unit-start set.
        for (i, byte) in head[4..].iter_mut().enumerate() {
            *byte = u8::try_from(i).unwrap();
        }
        if zero_length {
            head[3] |= 0x20;
            head[4] = 0;
        }
        let mut next = head;
        next[3] = (next[3] & 0xf0) | ((cc + 1) & 15);
        let other = ts_packet_payload_only(11, 0xbb);
        let original = [head, other, next].concat();
        let dir = tempfile::tempdir().unwrap();
        let spool = engaged_spool(dir.path().to_path_buf());
        spool.write_chunk(&original).unwrap();
        let transport = RecordingTransport {
            sent: Mutex::new(Vec::new()),
        };
        replay_all(&spool, &transport);
        let wire = transport.sent.lock().concat();
        assert_eq!(wire.len(), original.len() + TS_PACKET_LEN);
        assert_eq!(&wire[TS_PACKET_LEN..], original);
        assert_eq!(&wire[..6], &[0x47, 0x15, 0x21, 0x20 | previous, 183, 0x80]);
        assert_eq!(&wire[6..TS_PACKET_LEN], &[0xff; 182]);

        // FFmpeg's per-PID continuity check after the discontinuity reset.
        let mut counters = std::collections::BTreeMap::from([(0x21, 10)]);
        for packet in wire.as_chunks::<TS_PACKET_LEN>().0 {
            let pid = u16::from_be_bytes([packet[1] & 31, packet[2]]);
            let actual = packet[3] & 15;
            if let Some(last) = counters.insert(pid, actual) {
                assert_eq!(actual, (last + ((packet[3] >> 4) & 1)) & 15);
            }
        }
    }
}

#[test]
fn sets_bit_in_existing_adaptation_field() {
    let mut p = ts_packet_with_adaptation(3, 0xab);
    let mut expected = p;
    expected[5] = TS_DISCONTINUITY_BIT;
    assert_eq!(set_discontinuity_indicator(&mut p), Ok(None));
    assert_eq!(p, expected);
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
    let original = p;
    let marker = set_discontinuity_indicator(&mut p).unwrap().unwrap();
    assert_eq!(marker[3], 0x24, "adaptation only, previous counter");
    assert_eq!(marker[4], 183);
    assert_eq!(marker[5], TS_DISCONTINUITY_BIT);
    assert_eq!(p, original, "all 184 payload bytes and the header survive");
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
    assert_eq!(sent.len(), 3, "marker followed by both chunks");
    assert_eq!(sent[0][3] & 0x30, 0x20, "first packet is adaptation only");
    assert_eq!(
        sent[0][5] & TS_DISCONTINUITY_BIT,
        TS_DISCONTINUITY_BIT,
        "first drained packet is marked discontinuous"
    );
    assert_eq!(sent[1], chunk0);
    assert_eq!(
        sent[2],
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
