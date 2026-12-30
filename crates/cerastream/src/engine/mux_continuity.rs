//! A new mux starts its own counters, even when the receiver keeps reading.
use std::collections::BTreeMap;

use super::types::TS_PACKET_LEN as TS;

pub(super) fn pid(packet: &[u8; TS]) -> Option<u16> {
    let id = u16::from_be_bytes([packet[1] & 31, packet[2]]);
    (packet[0] == 0x47 && packet[1] & 0x80 == 0 && packet[3] & 0x30 != 0 && id != 0x1fff)
        .then_some(id)
}

/// The program clock in a packet, in 90 kHz ticks. The mux writes no finer part.
pub(super) fn clock(packet: &[u8; TS]) -> Option<u64> {
    if packet[3] & 0x20 == 0 || packet[4] < 7 || packet[5] & 0x10 == 0 {
        return None;
    }
    let mut stamp = [0; 8];
    stamp[2..].copy_from_slice(&packet[6..12]);
    Some(u64::from_be_bytes(stamp) >> 15)
}

#[derive(Default)]
pub(super) struct Accepted {
    last: BTreeMap<u16, u8>,
    clock: Option<u64>,
    partial: Option<(usize, u16, u8, Option<u64>)>,
}

impl Accepted {
    // The end of a retained record is packet aligned. A retry can start
    // inside a packet, even on a byte that looks like another sync byte.
    pub(super) fn record(&mut self, remaining: &[u8], count: usize) {
        let suffix = remaining.len() % TS;
        if let Some((needed, id, cc, stamp)) = self.partial.take() {
            if needed == suffix {
                if count < needed {
                    self.partial = Some((needed - count, id, cc, stamp));
                    return;
                }
                self.last.insert(id, cc);
                self.clock = stamp.or(self.clock);
            }
        }
        let accepted = count.saturating_sub(suffix);
        let packets = remaining[suffix..].as_chunks::<TS>().0;
        for packet in packets.iter().take(accepted / TS) {
            if let Some(id) = pid(packet) {
                self.last.insert(id, packet[3] & 15);
                self.clock = clock(packet).or(self.clock);
            }
        }
        let prefix = accepted % TS;
        if prefix != 0 {
            if let Some(packet) = packets.get(accepted / TS) {
                if let Some(id) = pid(packet) {
                    self.partial = Some((TS - prefix, id, packet[3] & 15, clock(packet)));
                }
            }
        }
    }

    pub(super) fn handover(&mut self) -> Phase {
        self.partial = None;
        Phase {
            opening: !self.last.is_empty(),
            clock: self.clock,
            previous: self.last.clone(),
            offsets: BTreeMap::new(),
        }
    }
}

// A complete first group may already contain both tables after early audio.
// Put the complete pair first when already available, without queuing
// for a late clock or changing the relative order of any media.
fn opening_tables(packets: &mut [[u8; TS]]) {
    let Some(start) = packets.iter().position(|p| p.starts_with(&[0x47, 0x40, 0])) else {
        return;
    };
    if start > 0
        && packets
            .get(start + 1)
            .is_some_and(|p| p.starts_with(&[0x47, 0x40, 32]))
    {
        packets[..start + 2].rotate_right(2);
    }
}

pub(super) struct Phase {
    opening: bool,
    /// The last clock on this connection. The next one has to be ahead of it.
    pub(super) clock: Option<u64>,
    previous: BTreeMap<u16, u8>,
    offsets: BTreeMap<u16, u8>,
}

impl Phase {
    // One offset per PID for this mux's lifetime. Never close a later gap.
    pub(super) fn translate(&mut self, bytes: &mut [u8]) {
        if !bytes.len().is_multiple_of(TS) {
            return;
        }
        let packets = bytes.as_chunks_mut::<TS>().0;
        if self.opening && !packets.is_empty() {
            self.opening = false;
            opening_tables(packets);
        }
        for packet in packets {
            let Some(id) = pid(packet) else { continue };
            let header = packet[3];
            if let Some(last) = self.previous.remove(&id) {
                let next = last + ((header >> 4) & 1);
                self.offsets.insert(id, next.wrapping_sub(header) & 15);
            }
            if let Some(offset) = self.offsets.get(&id) {
                packet[3] = (header & 0xf0) | (header.wrapping_add(*offset) & 15);
            }
        }
    }

    // A packet the mux did not write. The mux's first of that PID goes on from it.
    pub(super) fn number(&mut self, packet: &mut [u8; TS]) {
        let Some(id) = pid(packet) else { return };
        let payload = (packet[3] >> 4) & 1;
        let next = self.previous.get(&id).map_or(0, |last| last + payload) & 15;
        packet[3] = (packet[3] & 0xf0) | next;
        if payload == 1 {
            self.previous.insert(id, next);
        }
    }

    // Every packet from now on keeps the counter the mux gave it.
    pub(super) fn is_idle(&self) -> bool {
        self.previous.is_empty() && self.offsets.values().all(|offset| *offset == 0)
    }
}
