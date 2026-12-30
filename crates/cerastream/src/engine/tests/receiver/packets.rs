use super::{map, PAT, TS};

// Emit context only on rejection. A missing field is not a zero flag or a zero anchor.
pub(super) struct PacketContext<'a> {
    pub(super) raw: &'a [u8],
    pub(super) at: usize,
    pub(super) anchor: Option<usize>,
    pub(super) epoch: Option<u64>,
    pub(super) pes: Option<usize>,
}

impl Drop for PacketContext<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let at = self.at;
        let b = &self.raw[at..at + TS];
        let pid = |row: &[u8]| u16::from_be_bytes([row[1] & 31, row[2]]);
        let prev = self.raw[..at]
            .rchunks_exact(TS)
            .find(|r| pid(r) == pid(b))
            .map(|r| r[3] & 15);
        let afc = (b[3] >> 4) & 3;
        let length = (afc & 2 != 0).then_some(b[4]);
        let flags = length.filter(|n| *n > 0).map(|_| b[5]);
        let offset = match afc {
            1 => Some(4),
            3 => Some(5 + usize::from(b[4])),
            _ => None,
        };
        let header = |pos: usize| self.raw.get(pos..pos + 40);
        eprintln!("packet-failure ts={} byte={at} pid={} pusi={} cc={} previous_cc={prev:?} afc={afc} adaptation_length={length:?} flags={flags:02x?} payload_offset={offset:?} anchor={:?} epoch90={:?} pes_start={:?} header={:02x?} previous={:02x?} next={:02x?}",
            at / TS, pid(b), b[1] & 64 != 0, b[3] & 15, self.anchor, self.epoch, self.pes,
            &b[..40], at.checked_sub(TS).and_then(header), header(at + TS));
    }
}

pub(super) fn packet<'a>(
    b: &'a [u8],
    at: usize,
    continuity: &mut [Option<u8>; 4],
) -> (u16, bool, u8, &'a [u8]) {
    assert_eq!(b[0], 0x47);
    assert_eq!(b[1] & 0xa0, 0);
    let first = b[1] & 64 != 0;
    let pid = u16::from_be_bytes([b[1] & 31, b[2]]);
    let slot = match pid {
        0 => 0,
        32 => 1,
        65 => 2,
        66 => 3,
        _ => panic!("unexpected PID {pid}"),
    };
    let cc = b[3] & 15;
    if let Some(next) = continuity[slot].replace((cc + 1) & 15) {
        assert_eq!(cc, next, "continuity PID {pid} at {at}");
    }
    let offset = match b[3] >> 4 {
        1 => 4,
        3 => 5 + usize::from(b[4]),
        _ => panic!("invalid transport flags at {at}"),
    };
    assert!(offset < TS);
    let flags = if offset > 5 { b[5] } else { 0 };
    assert!(
        matches!(flags, 0 | 0x10 | 0x40 | 0x50),
        "unsupported adaptation flags"
    );
    assert!(
        flags == 0 || (pid == 65 && first) || (pid == 66 && first && flags == 64),
        "flags outside video start"
    );
    if offset > 5 {
        let used = if flags & 16 != 0 { 12 } else { 6 };
        assert!(used <= offset && b[used..offset].iter().all(|v| *v == 255));
    }
    let p = &b[offset..];
    (pid, first, flags, p)
}

// The continuous raw tap can start anywhere. Fix the first real pair before
// the observation baseline. Never search past a failed pair or a decoded IDR.
pub(in super::super) fn tables(raw: &[u8]) -> Option<usize> {
    assert_eq!(raw.len() % TS, 0);
    let mut continuity = [None; 4];
    let mut packets = raw.as_chunks::<TS>().0.iter().enumerate();
    while let Some((i, b)) = packets.next() {
        let at = i * TS;
        let _context = PacketContext {
            raw,
            at,
            anchor: None,
            epoch: None,
            pes: None,
        };
        let (pid, first, flags, p) = packet(b, at, &mut continuity);
        if matches!(pid, 65 | 66) {
            continue;
        }
        assert!(first && flags == 0);
        if pid == 32 {
            assert_eq!(at, 0);
            map(p);
            continue;
        }
        assert_eq!(p, PAT);
        let (_, row) = packets.next()?;
        drop(_context);
        let _pair = PacketContext {
            raw,
            at: at + TS,
            anchor: Some(at),
            epoch: None,
            pes: None,
        };
        let (id, start, flags, data) = packet(row, at + TS, &mut continuity);
        assert_eq!((id, start, flags), (32, true, 0));
        map(data);
        return Some(at);
    }
    None
}
