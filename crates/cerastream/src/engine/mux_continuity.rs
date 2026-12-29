//! A new mux starts its own counters, even when the receiver keeps reading.
use std::collections::BTreeMap;

use gstreamer::{self as gst, prelude::*};
use parking_lot::Mutex;

use super::types::TS_PACKET_LEN as TS;

fn pid(packet: &[u8; TS]) -> Option<u16> {
    let id = u16::from_be_bytes([packet[1] & 31, packet[2]]);
    (packet[0] == 0x47 && packet[1] & 0x80 == 0 && packet[3] & 0x30 != 0 && id != 0x1fff)
        .then_some(id)
}

#[derive(Default)]
pub(super) struct Accepted {
    last: BTreeMap<u16, u8>,
    partial: Option<(usize, u16, u8)>,
}

impl Accepted {
    // The end of a retained record is packet aligned. A retry can start
    // inside a packet, even on a byte that looks like another sync byte.
    pub(super) fn record(&mut self, remaining: &[u8], count: usize) {
        let suffix = remaining.len() % TS;
        if let Some((needed, id, cc)) = self.partial.take() {
            if needed == suffix {
                if count < needed {
                    self.partial = Some((needed - count, id, cc));
                    return;
                }
                self.last.insert(id, cc);
            }
        }
        let accepted = count.saturating_sub(suffix);
        let packets = remaining[suffix..].as_chunks::<TS>().0;
        for packet in packets.iter().take(accepted / TS) {
            if let Some(id) = pid(packet) {
                self.last.insert(id, packet[3] & 15);
            }
        }
        let prefix = accepted % TS;
        if prefix != 0 {
            if let Some(packet) = packets.get(accepted / TS) {
                if let Some(id) = pid(packet) {
                    self.partial = Some((TS - prefix, id, packet[3] & 15));
                }
            }
        }
    }

    pub(super) fn handover(&mut self) -> Phase {
        self.partial = None;
        Phase {
            opening: !self.last.is_empty(),
            previous: self.last.clone(),
            offsets: BTreeMap::new(),
        }
    }
}

// Only a PCR carrier triggers the stock mux's opening tables. Earlier
// audio can therefore precede both tables in the first aligned group.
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

    // Install before PLAYING and before the program taps. RAM, spool and
    // retries then all use the very same bytes, with no second translation.
    pub(super) fn install(self, sink: &gst::Element) {
        if self.previous.is_empty() {
            return;
        }
        let Some(pad) = sink.static_pad("sink") else {
            return;
        };
        let phase = Mutex::new(self);
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                let mut phase = phase.lock();
                let mut adjust = |buffer: &mut gst::BufferRef| {
                    if let Ok(mut bytes) = buffer.map_writable() {
                        phase.translate(&mut bytes);
                    }
                };
                if let Some(list) = info.buffer_list_mut() {
                    let list = list.make_mut();
                    for i in 0..list.len() {
                        if let Some(buffer) = list.get_mut(i) {
                            adjust(buffer);
                        }
                    }
                } else if let Some(buffer) = info.buffer_mut() {
                    adjust(buffer.make_mut());
                }
                gst::PadProbeReturn::Ok
            },
        );
    }
}
