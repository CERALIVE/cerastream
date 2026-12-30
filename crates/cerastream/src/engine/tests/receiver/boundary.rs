//! The fixture's single-program H.264/AAC mux. Never infer EOF from a TS group.
const TS: usize = 188;
const PAT: &[u8] = &[
    0, 0, 176, 13, 0, 1, 193, 0, 0, 0, 1, 224, 32, 162, 195, 41, 65,
];
// The first map, CRC and all later maps are checked on the complete recording.
fn map(p: &[u8]) {
    assert_eq!(&p[..2], &[0, 2]);
    assert_eq!(u16::from_be_bytes([p[9] & 31, p[10]]), 65);
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Cut {
    pub bytes: std::ops::Range<usize>,
    pub pts: Vec<u64>,
    pub epoch: u64,
    pub leading: usize,
    pub pictures: usize,
    pub first_idr: usize,
}

#[path = "slices.rs"]
mod slices;
use slices::{check_picture, timestamp};
#[path = "packets.rs"]
mod packets;
pub(super) use packets::tables;
use packets::{packet, PacketContext};

// One clock group, zero PCR extension, no wrap. The pinned demux truncates
// the two absolute 90 kHz clocks separately, not their elapsed duration.
fn decoded_ns(stamp: u64, epoch: u64) -> u64 {
    assert!(stamp < 1 << 33 && epoch < 1 << 33);
    let ns = |ticks: u64| ticks.checked_mul(100_000).unwrap() / 9;
    ns(stamp)
        .checked_sub(ns(epoch))
        .expect("picture precedes selected PCR epoch")
}

#[test]
fn absolute_clocks_are_converted_before_subtraction() {
    // These adjacent ticks straddle a nanosecond rounding boundary.
    assert_eq!(decoded_ns(324_000_009, 324_000_008), 11_112);
}

fn picture_clock(b: &[u8], p: &[u8], stamp: u64) -> u64 {
    assert!(TS - p.len() >= 12 && b[10] & 127 == 126 && b[11] == 0);
    let pcr =
        (u64::from(u32::from_be_bytes(b[6..10].try_into().unwrap())) << 1) | u64::from(b[10] >> 7);
    assert_eq!(stamp.checked_sub(pcr), Some(11_250));
    pcr
}

fn check_table(
    pid: u16,
    p: &[u8],
    at: usize,
    anchor: usize,
    start: &mut Option<usize>,
    pending_table: bool,
) {
    if pid == 0 {
        assert_eq!(p, PAT);
        assert_eq!(*start.get_or_insert(at), anchor);
    } else {
        map(p);
        assert!(pending_table || at == 0);
    }
}

// Only a missing future witness can return None. Reject malformed bytes now;
// never scan past a broken PES to find an easier keyframe or earlier end.
pub(super) fn cut(raw: &[u8], floor: usize, fps: u64, size: &str, anchor: usize) -> Option<Cut> {
    assert!(floor > 0 && raw.len() >= floor && matches!(fps, 25 | 30));
    assert_eq!(raw.len() % TS, 0);
    let mut continuity = [None; 4];
    let mut pending_table = false;
    let mut start = None;
    let mut epoch = None;
    let mut first_pts = None;
    let (mut low, mut high) = (0_i64, 0_i64);
    let mut unit = Vec::new();
    let mut pes = None;
    let mut length = 0;
    let mut random = false;
    let mut leading = 0;
    let mut pictures: usize = 0;
    let mut warmup = 0;
    let mut layout = None;
    let mut first_idr = None;
    // An IDR can precede the first PCR in this cut. Keep every stamp until
    // that real epoch is known; never borrow a warmup or witness clock.
    let mut pts: Vec<u64> = Vec::new();
    for (i, b) in raw.as_chunks::<TS>().0.iter().enumerate() {
        let at = i * TS;
        let _context = PacketContext {
            raw,
            at,
            anchor: Some(anchor),
            epoch,
            pes,
        };
        let (pid, first, flags, p) = packet(b, at, &mut continuity);
        if pending_table {
            assert_eq!(pid, 32);
        }
        if pid == 66 {
            continue;
        }
        if pid != 65 {
            assert!(first && flags == 0);
            assert!(unit.is_empty() || unit.len() == length);
            check_table(pid, p, at, anchor, &mut start, pending_table);
            pending_table = pid == 0;
            continue;
        }
        if first {
            if !unit.is_empty() {
                assert_eq!(unit.len(), length, "short PES before {at}");
                let starts = check_picture(&unit, random, size);
                // The same live encoder must keep its own partition throughout this window.
                assert_eq!(
                    layout.get_or_insert_with(|| starts.clone()),
                    &starts,
                    "slice layout changed"
                );
                pictures += 1;
            }
            pes = Some(at);
            random = flags & 64 != 0;
            let stamp = timestamp(p, random);
            length = 6 + usize::from(u16::from_be_bytes([p[4], p[5]]));
            assert!(length >= p.len() && length > 25);
            // One rounding phase for the entire capture, including the witness.
            let origin = *first_pts.get_or_insert(stamp);
            let ideal = u64::try_from(pictures)
                .unwrap()
                .checked_mul(90_000 / fps)
                .unwrap();
            let error = i64::try_from(stamp.checked_sub(origin).unwrap())
                .unwrap()
                .checked_sub(i64::try_from(ideal).unwrap())
                .unwrap();
            low = low.min(error);
            high = high.max(error);
            assert!(high.checked_sub(low).unwrap() <= 1, "drifting PTS at {at}");
            let clock = (flags & 16 != 0).then(|| picture_clock(b, p, stamp));
            if at < anchor {
                warmup += 1;
            }
            if at >= floor && at > anchor && pictures - warmup >= 120 {
                let epoch = epoch.expect("no PCR after table anchor before witness");
                assert!(pts.len() > fps as usize);
                for stamp in &mut pts {
                    *stamp = decoded_ns(*stamp, epoch);
                }
                return Some(Cut {
                    bytes: start.unwrap()..at,
                    pts,
                    epoch,
                    leading,
                    pictures: pictures - warmup,
                    first_idr: first_idr.unwrap(),
                });
            }
            if start.is_some() && epoch.is_none() {
                epoch = clock;
            }
            if random && at >= anchor {
                assert_eq!(start, Some(anchor));
                first_idr.get_or_insert(at);
            }
            if first_idr.is_some() {
                pts.push(stamp);
            }
            unit.clear();
        } else {
            assert_eq!(flags, 0);
            if first_pts.is_none() {
                assert!(start.is_none());
                leading += p.len();
                continue;
            }
        }
        unit.extend_from_slice(p);
        assert!(unit.len() <= length, "extra video payload at {at}");
    }
    None
}
