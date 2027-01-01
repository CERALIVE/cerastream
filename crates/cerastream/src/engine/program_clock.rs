//! One program clock, on the picture's track from the first packet.
//!
//! The mux gives the clock to the first track whose caps it knows, and writes neither tables
//! nor a clock before that track has data. Sound is often ready first. So [`declare`] tells
//! the mux what the picture will be before anything can push, and [`Opening`] writes the
//! tables and the clock that early sound needs until the mux's own arrive with a picture.
use cerastream_ipc::EngineError;
use gstreamer::{self as gst, prelude::*};
use parking_lot::Mutex;

use super::mux_continuity::{clock, pid, Phase};
use super::types::TS_PACKET_LEN as TS;
use super::{launch_watch, program_map, program_picture, Session};

type Packet = [u8; TS];

/// Packets in one group, the mux's `alignment`.
const GROUP: usize = 7;
/// A null packet, which a receiver skips.
const FILLER: Packet = {
    let mut packet = [0xff; TS];
    packet[0] = 0x47;
    packet[1] = 0x1f;
    packet[3] = 0x10;
    packet
};

// The mux's own timing: how far the clock leads, and how often it and the tables repeat.
const LEAD: u64 = 11_250;
const CLOCK_EVERY: u64 = 3_600;
const TABLES_EVERY: u64 = 9_000;
/// Stamps count 90 kHz ticks in 33 bits.
const WRAP: u64 = 1 << 33;

/// How far `now` is past `then`. `None` if it is not.
fn past(now: u64, then: u64) -> Option<u64> {
    let ticks = now.wrapping_sub(then) % WRAP;
    (1..WRAP / 2).contains(&ticks).then_some(ticks)
}

/// Name the picture's codec on its mux pad. The graph fixes that codec and the pad accepts no
/// other, so this only comes early. The picture's own events replace it. Going back to READY
/// clears it, so it belongs right before the graph plays, when nothing can push yet.
pub(super) fn declare(program: &gst::Element) -> Result<(), EngineError> {
    let pipeline = program.downcast_ref::<gst::Pipeline>();
    let Some((pipeline, graph)) = pipeline.and_then(|p| Some((p, launch_watch::watch(p)?))) else {
        return Ok(());
    };
    let (pid, kind) = graph.state.lock().pictures.video();
    let pad = pipeline
        .by_name("mux")
        .and_then(|mux| mux.static_pad(&format!("sink_{pid}")));
    let Some(pad) = pad else {
        // Transport-only sessions have no program.
        return Ok(());
    };
    let refused = |what: String| {
        EngineError::Internal(format!("cannot name the picture on {}: {what}", pad.name()))
    };
    pad.set_active(true).map_err(|e| refused(e.to_string()))?;
    for event in [
        gst::event::StreamStart::new("program-picture"),
        gst::event::Caps::new(&program_picture::units(kind)),
    ] {
        pad.store_sticky_event(&event)
            .map_err(|e| refused(e.to_string()))?;
    }
    Ok(())
}

/// The program from its first packet to the mux's first clock that goes on from this one.
struct Opening {
    video: u16,
    tables: Option<u64>,
    clock: Option<u64>,
    /// The mux has begun to write its own.
    picture: bool,
}

impl Opening {
    /// What has to go before the sound that starts at `time`.
    fn before(&mut self, time: u64, map: impl FnOnce() -> Option<Vec<u8>>) -> Vec<Packet> {
        let now = time.wrapping_sub(LEAD) % WRAP;
        let due = |last: Option<u64>, every: u64| {
            last.is_none_or(|last| past(now, last).is_some_and(|ticks| ticks >= every))
        };
        let mut packets = Vec::new();
        // The previous graph's clock sets a floor, not a repeat interval.
        let interval = if self.tables.is_none() {
            1
        } else {
            CLOCK_EVERY
        };
        if self.picture || !due(self.clock, interval) {
            return packets;
        }
        if due(self.tables, TABLES_EVERY) {
            let Some(entries) = map() else {
                // A track is still being linked. Its sound cannot have come this far.
                return packets;
            };
            packets.extend(program_map::tables(self.video, &entries));
            self.tables = Some(now);
        }
        packets.push(clock_packet(self.video, now));
        self.clock = Some(now);
        packets
    }

    /// Whether the mux's clock goes on from the last one sent. A first picture can be older
    /// than the sound before it. Its clock would step back, so leave it out until one is ahead.
    fn hand_over(&mut self, packet: &mut Packet) -> bool {
        self.picture = true;
        let Some(last) = self.clock else {
            return true;
        };
        let Some(now) = clock(packet) else {
            return false;
        };
        if past(now, last).is_some() {
            return true;
        }
        packet[5] &= !0x10;
        packet[6..12].fill(0xff);
        false
    }
}

struct Program {
    opening: Option<Opening>,
    phase: Phase,
}

impl Program {
    fn new(video: u16, phase: Phase) -> Self {
        Self {
            opening: Some(Opening {
                video,
                tables: None,
                clock: phase.clock,
                picture: false,
            }),
            phase,
        }
    }

    /// Nothing is left to add or to renumber.
    fn done(&self) -> bool {
        self.opening.is_none() && self.phase.is_idle()
    }

    /// The mux's packets in their order, with what they lack before them.
    fn open(&mut self, muxed: &[Packet], map: &dyn Fn() -> Option<Vec<u8>>) -> Vec<Packet> {
        let mut packets = Vec::with_capacity(muxed.len() + GROUP);
        for packet in muxed {
            let mut packet = *packet;
            if let Some(opening) = &mut self.opening {
                if pid(&packet) == Some(opening.video) {
                    if opening.hand_over(&mut packet) {
                        self.opening = None;
                    }
                } else if let Some(time) = sound_time(&packet) {
                    for mut added in opening.before(time, map) {
                        self.phase.number(&mut added);
                        packets.push(added);
                    }
                }
            }
            self.phase.translate(&mut packet);
            packets.push(packet);
        }
        packets.resize(packets.len().next_multiple_of(GROUP), FILLER);
        packets
    }

    /// The groups to send instead. `None` if the mux's own go on.
    fn pass(
        &mut self,
        list: &mut gst::BufferList,
        map: &dyn Fn() -> Option<Vec<u8>>,
    ) -> Option<gst::BufferList> {
        if self.opening.is_none() {
            let list = list.make_mut();
            for i in 0..list.len() {
                if let Some(mut bytes) = list.get_mut(i).and_then(|b| b.map_writable().ok()) {
                    self.phase.translate(&mut bytes);
                }
            }
            return None;
        }
        let mut muxed = Vec::new();
        for buffer in list.iter() {
            // The appsink cannot read it either, and refuses the program for it.
            let bytes = buffer.map_readable().ok()?;
            muxed.extend_from_slice(bytes.as_chunks::<TS>().0);
        }
        let pts = list.get(0).and_then(|buffer| buffer.pts());
        let groups = self.open(&muxed, map);
        if groups == muxed {
            return None;
        }
        // Use the mux's system allocator. Wrapping a Vec here registers a
        // process-wide Rust allocator on the first stream and retains it.
        groups
            .chunks(GROUP)
            .map(|group| {
                let bytes = group.as_flattened();
                let mut buffer = gst::Buffer::with_size(bytes.len()).ok()?;
                let writable = buffer.get_mut()?;
                writable.copy_from_slice(0, bytes).ok()?;
                writable.set_pts(pts);
                Some(buffer)
            })
            .collect()
    }
}

/// When the sound that starts in this packet plays.
fn sound_time(packet: &Packet) -> Option<u64> {
    if packet[1] & 0x40 == 0 || packet[3] & 0x10 == 0 {
        return None;
    }
    let start = if packet[3] & 0x20 == 0 {
        4
    } else {
        5 + usize::from(packet[4])
    };
    let pes = packet.get(start..)?;
    let flags = pes.get(7).filter(|_| pes.starts_with(&[0, 0, 1]))?;
    let stamp = match flags >> 6 {
        2 => pes.get(9..14)?,
        // The mux's clock follows the decoding time.
        3 => pes.get(14..19)?,
        _ => return None,
    };
    let word = |i: usize| u64::from(u16::from_be_bytes([stamp[i], stamp[i + 1]]) >> 1);
    Some((u64::from(stamp[0] & 14) << 29) | (word(1) << 15) | word(3))
}

/// A clock on the picture's track that carries nothing of a picture.
fn clock_packet(video: u16, now: u64) -> Packet {
    let [hi, lo] = video.to_be_bytes();
    let mut packet = [0xff; TS];
    packet[..6].copy_from_slice(&[0x47, hi, lo, 0x20, 183, 0x10]);
    packet[6..12].copy_from_slice(&((now << 15) | 0x7e00).to_be_bytes()[2..]);
    packet
}

/// Install before PLAYING and before the program taps, behind the map completion. RAM, spool
/// and retries then all use the very same bytes.
pub(super) fn install(session: &Session) {
    let Some(sink) = session.program_sink.static_pad("sink") else {
        return;
    };
    let video = session.picture.graph.state.lock().pictures.video();
    let phase = session.egress.accepted.lock().handover();
    attach(&sink, video, phase);
}

fn attach(sink: &gst::Pad, video: (u16, u8), phase: Phase) {
    let program = Mutex::new(Program::new(video.0, phase));
    // The mux only pushes lists.
    sink.add_probe(gst::PadProbeType::BUFFER_LIST, move |pad, info| {
        let Some(list) = info.buffer_list_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        let map = || program_map::streams(&pad.peer()?.parent_element()?, video);
        let (groups, done) = {
            let mut program = program.lock();
            (program.pass(list, &map), program.done())
        };
        // The mux's list is released here, outside the lock.
        if let Some(groups) = groups {
            *list = groups;
        }
        if done {
            gst::PadProbeReturn::Remove
        } else {
            gst::PadProbeReturn::Ok
        }
    });
}

#[cfg(test)]
#[path = "tests/program_clock.rs"]
mod tests;
