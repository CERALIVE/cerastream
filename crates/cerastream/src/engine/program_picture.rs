//! One bounded observer of the local program, not a decoder or a delivery counter.
use super::launch_watch::Watch;
use cerastream_core::graph::VideoCodec;
use cerastream_ipc::EngineError;
use gstreamer::{self as gst, prelude::*};
use std::sync::{atomic::Ordering, Arc};

mod sps;

const TS: usize = 188;

pub(super) fn pad_pid(pad: &gst::Pad) -> Option<u16> {
    pad.name()
        .strip_prefix("sink_")
        .and_then(|s| s.parse().ok())
        .filter(|p| (0x10..0x1fff).contains(p))
}

/// The only picture the program mux takes, by its stream type in the map.
pub(super) fn units(kind: u8) -> gst::Caps {
    let codec = if kind == 0x24 {
        VideoCodec::H265
    } else {
        VideoCodec::H264
    };
    gst::Caps::builder(codec.info().media_type)
        .field("stream-format", "byte-stream")
        .field("alignment", "au")
        .build()
}

pub(super) fn bind(
    pipeline: &gst::Pipeline,
    codec: VideoCodec,
    graph: &Arc<Watch>,
) -> Result<(), EngineError> {
    let missing = || EngineError::Internal("cannot observe program mux video".into());
    let mux = pipeline.by_name("mux").ok_or_else(missing)?;
    let pads = mux.sink_pads();
    let [video] = pads.as_slice() else {
        return Err(missing());
    };
    let pid = pad_pid(video).ok_or_else(missing)?;
    let pictures = Pictures::new(pid, codec == VideoCodec::H265);
    // Keep the frozen parser -> mux edge. Narrow the mux's actual response,
    // including the caller's filter, rather than manufacturing supported caps.
    let units = units(pictures.video().1);
    graph.state.lock().pictures = pictures;
    video
        .add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
            if info.mask.contains(gst::PadProbeType::PULL) {
                if let Some(gst::QueryViewMut::Caps(caps)) = info.query_mut().map(|q| q.view_mut())
                {
                    if let Some(reply) = caps.result() {
                        let narrowed = reply.intersect(&units);
                        caps.set_result(&narrowed);
                    }
                }
            }
            gst::PadProbeReturn::Ok
        })
        .ok_or_else(missing)?;
    let owner = graph.clone();
    video
        .add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM
                | gst::PadProbeType::EVENT_FLUSH
                | gst::PadProbeType::BUFFER
                | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                if !owner.observing.load(Ordering::Acquire) {
                    return gst::PadProbeReturn::Remove;
                }
                if let Some(event) = info.event() {
                    match event.view() {
                        gst::EventView::Caps(c) => {
                            let valid = c.caps().structure(0).is_some_and(|s| {
                                s.name() == codec.info().media_type
                                    && s.get::<&str>("stream-format") == Ok("byte-stream")
                                    && s.get::<&str>("alignment") == Ok("au")
                                    && s.get::<&str>("interlace-mode")
                                        .map_or(!s.has_field("interlace-mode"), |v| {
                                            v == "progressive"
                                        })
                            });
                            owner.state.lock().pictures.negotiate(valid);
                        }
                        gst::EventView::FlushStart(_) | gst::EventView::FlushStop(_) => {
                            owner.state.lock().pictures.invalidate()
                        }
                        _ => {}
                    }
                }
                if info
                    .buffer()
                    .map(|b| &**b)
                    .into_iter()
                    .chain(info.buffer_list().into_iter().flat_map(|l| l.iter()))
                    .any(|b| {
                        b.flags().intersects(
                            gst::BufferFlags::GAP
                                | gst::BufferFlags::CORRUPTED
                                | gst::BufferFlags::DECODE_ONLY,
                        )
                    })
                {
                    owner.state.lock().pictures.invalidate();
                }
                gst::PadProbeReturn::Ok
            },
        )
        .ok_or_else(missing)?;
    Ok(())
}

#[derive(Default)]
pub(super) struct Pictures {
    pid: u16,
    hevc: bool,
    ready: bool,
    broken: bool,
    continuity: Option<u8>,
    pes: Option<Unit>,
    complete: u64,
    wanted: Option<Wanted>,
}

/// A keyframe of one size, and the chunks of the send ring that hold it.
struct Wanted {
    size: (u32, u32),
    chunk: u64,
    found: Option<(u64, u64)>,
}

impl Pictures {
    pub(super) fn video(&self) -> (u16, u8) {
        (self.pid, if self.hevc { 0x24 } else { 0x1b })
    }

    fn new(pid: u16, hevc: bool) -> Self {
        Self {
            pid,
            hevc,
            ..Default::default()
        }
    }

    /// Looks for a keyframe of `size` in a program that already runs.
    pub(super) fn of_size((pid, kind): (u16, u8), size: (u32, u32)) -> Self {
        Self {
            ready: true,
            wanted: Some(Wanted {
                size,
                chunk: 0,
                found: None,
            }),
            ..Self::new(pid, kind == 0x24)
        }
    }

    /// The mux wrote `bytes`, which went into the send ring as `chunk`. Without one the
    /// ring refused them, and the picture they belong to is not whole.
    pub(super) fn queued(&mut self, chunk: Option<u64>, bytes: &[u8]) {
        if let Some((wanted, chunk)) = self.wanted.as_mut().zip(chunk) {
            wanted.chunk = chunk;
            self.group(bytes);
        } else {
            self.invalidate();
        }
        if std::mem::take(&mut self.broken) {
            self.continuity = None;
        }
    }

    pub(super) fn found(&self) -> Option<(u64, u64)> {
        self.wanted.as_ref()?.found
    }

    fn negotiate(&mut self, valid: bool) {
        if !valid {
            self.invalidate();
        }
        self.ready = valid;
    }
    pub(super) fn invalidate(&mut self) {
        self.broken = true;
        self.pes = None;
    }
    pub(super) fn count(&self) -> u64 {
        self.complete
    }
    pub(super) fn started(&self, cut: u64) -> bool {
        self.ready
            && !self.broken
            && (self.complete > cut
                || (self.complete == cut && self.pes.as_ref().is_some_and(|p| p.slice)))
    }
    pub(super) fn advanced(&self, cut: u64) -> bool {
        self.ready && !self.broken && self.complete.saturating_sub(cut) >= 2
    }
    pub(super) fn group(&mut self, bytes: &[u8]) {
        if self.broken {
            return;
        }
        let (packets, remainder) = bytes.as_chunks::<TS>();
        if !remainder.is_empty() || packets.iter().any(|ts| self.packet(ts).is_none()) {
            self.invalidate();
        }
    }

    fn finish(&mut self) -> Option<()> {
        let unit = self.pes.take()?;
        if unit.slice {
            self.complete = self.complete.checked_add(1)?;
        }
        if let Some(wanted) = &mut self.wanted {
            if wanted.found.is_none()
                && unit.keyframe
                && sps::size(&unit.header_bytes, self.hevc) == Some(wanted.size)
            {
                wanted.found = Some((unit.chunk, wanted.chunk));
            }
        }
        Some(())
    }

    fn packet(&mut self, ts: &[u8]) -> Option<()> {
        if ts[0] != 0x47 {
            return None;
        }
        if (u16::from_be_bytes([ts[1], ts[2]]) & 0x1fff) != self.pid {
            return Some(());
        }
        // It joined in the middle of a picture.
        if self.wanted.is_some() && self.pes.is_none() && ts[1] & 0x40 == 0 {
            self.continuity = None;
            return Some(());
        }
        if ts[1] & 0x80 != 0 || ts[3] & 0xc0 != 0 || ts[3] & 0x30 == 0 {
            return None;
        }
        let mut data = &ts[4..];
        if ts[3] & 0x20 != 0 {
            if data[0] != 0 && data[1] & 0x80 != 0 {
                return None;
            }
            data = data.get(1 + usize::from(data[0])..)?;
        }
        if ts[3] & 0x10 == 0 {
            // Early sound needs the clock before there is any picture.
            return data.is_empty().then_some(());
        }
        if !self.ready {
            return None;
        }
        let cc = ts[3] & 15;
        if self.continuity.is_some_and(|last| cc != (last + 1) & 15) || data.is_empty() {
            return None;
        }
        self.continuity = Some(cc);
        if ts[1] & 0x40 != 0 {
            // The program mux puts the PES header in the first TS packet.
            let header = data.get(..9)?;
            if !header.starts_with(&[0, 0, 1])
                || header[3] & 0xf0 != 0xe0
                || header[6] & 0xc0 != 0x80
            {
                return None;
            }
            let optional = usize::from(header[8]);
            let stamp = match header[7] >> 6 {
                0 => 0,
                2 => 5,
                3 => 10,
                _ => return None,
            };
            if optional < stamp {
                return None;
            }
            let size = usize::from(u16::from_be_bytes([header[4], header[5]]));
            let left = if size == 0 {
                None
            } else {
                Some(size.checked_sub(3 + optional)?)
            };
            data = data.get(9 + optional..)?;
            if let Some(unit) = &self.pes {
                if unit.left.is_some() {
                    return None;
                }
                self.finish()?;
            }
            self.pes = Some(Unit {
                left,
                chunk: self.wanted.as_ref().map_or(0, |wanted| wanted.chunk),
                ..Default::default()
            });
        }
        let unit = self.pes.as_mut()?;
        if let Some(remaining) = &mut unit.left {
            *remaining = remaining.checked_sub(data.len())?;
        }
        for &byte in data {
            unit.scan(byte, self.hevc)?;
        }
        if unit.left == Some(0) {
            self.finish()?;
        }
        Some(())
    }
}

#[derive(Default)]
struct Unit {
    left: Option<usize>,
    zeros: u8,
    header: u8,
    vcl: bool,
    key_vcl: bool,
    slice: bool,
    keyframe: bool,
    /// Whether the bytes belong to a sequence header, kept in `header_bytes`.
    in_header: bool,
    header_bytes: Vec<u8>,
    /// Where in the send ring the unit begins.
    chunk: u64,
}

impl Unit {
    fn scan(&mut self, b: u8, hevc: bool) -> Option<()> {
        if self.in_header && self.header_bytes.len() < sps::LONGEST {
            self.header_bytes.push(b);
        }
        if self.header == 1 {
            if b & 0x80 != 0 {
                return None;
            }
            let kind = if hevc { (b >> 1) & 63 } else { b & 31 };
            self.vcl = if hevc {
                kind <= 31
            } else {
                matches!(kind, 1 | 2 | 5)
            };
            self.key_vcl = if hevc {
                (16..=21).contains(&kind)
            } else {
                kind == 5
            };
            self.in_header = kind == if hevc { 33 } else { 7 };
            if self.in_header {
                self.header_bytes.clear();
            }
            self.header = if hevc { 2 } else { 3 };
        } else if self.header == 2 {
            if b & 7 == 0 {
                return None;
            }
            self.header = 3;
        } else if self.header == 3 {
            // first_mb_in_slice ue(0), or first_slice_segment_in_pic_flag.
            if self.vcl && b & 0x80 != 0 {
                if self.slice {
                    return None;
                }
                self.slice = true;
                self.keyframe = self.key_vcl;
            }
            self.header = 0;
        } else if b == 1 && self.zeros >= 2 {
            self.header = 1;
        }
        self.zeros = if b == 0 {
            self.zeros.saturating_add(1)
        } else {
            0
        };
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_program_mux_accepts_whole_pictures_without_widening_a_filter() {
        gst::init().unwrap();
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let pipeline = gst::Pipeline::new();
            let mux = gst::ElementFactory::make("mpegtsmux")
                .name("mux")
                .build()
                .unwrap();
            pipeline.add(&mux).unwrap();
            let video = mux.request_pad_simple("sink_%d").unwrap();
            let graph = Arc::new(Watch::default());
            bind(&pipeline, codec, &graph).unwrap();
            let answer = video.query_caps(None);
            assert_eq!(answer.size(), 1);
            let caps = answer.structure(0).unwrap();
            assert_eq!(caps.name(), codec.info().media_type);
            assert_eq!(caps.get::<&str>("alignment"), Ok("au"));
            let nal = gst::Caps::builder(codec.info().media_type)
                .field("alignment", "nal")
                .build();
            assert!(video.query_caps(Some(&nal)).is_empty());
            mux.release_request_pad(&video);
        }
    }
    fn packet(n: u8, start: bool, data: &[u8]) -> [u8; TS] {
        let mut ts = [0xff; TS];
        let at = TS - data.len();
        ts[..6].copy_from_slice(&[
            0x47,
            if start { 0x40 } else { 0 },
            65,
            0x30 | n,
            u8::try_from(at - 5).unwrap(),
            0,
        ]);
        ts[at..].copy_from_slice(data);
        ts
    }
    fn unit(n: u8, bytes: &[u8], bounded: bool) -> [u8; TS] {
        let len = if bounded {
            u8::try_from(bytes.len() + 3).unwrap()
        } else {
            0
        };
        packet(
            n,
            true,
            &[&[0, 0, 1, 0xe0, 0, len, 0x80, 0, 0][..], bytes].concat(),
        )
    }
    #[test]
    fn split_multislice_and_old_partial_need_two_new_completions() {
        for (hevc, slices) in [
            (false, &[0x65, 0x80, 0, 0, 1, 0x41, 0x40][..]),
            (true, &[0x26, 1, 0x80, 0, 0, 1, 2, 1, 0x40][..]),
        ] {
            let mut p = Pictures::new(65, hevc);
            p.negotiate(true);
            p.group(&unit(14, &[0, 0], false));
            p.group(&packet(15, false, &[&[1][..], slices].concat()));
            assert!(p.started(0));
            assert_eq!(p.count(), 0);
            let body = [&[0, 0, 0, 1][..], slices].concat();
            p.group(&unit(0, &body, true));
            assert_eq!(p.count(), 2);
            assert!(!p.advanced(1));
            p.group(&unit(1, &body, true));
            assert!(p.advanced(1));
        }
    }
    #[test]
    fn a_resize_needs_the_first_slice_of_the_keyframe_itself() {
        let mut false_proofs = Vec::new();
        for (kind, prefix, size, key, next) in [
            (
                0x1b,
                &[0, 0, 1, 0x67][..],
                &sps::MPP_720P[..],
                &[0, 0, 1, 0x65][..],
                &[0x41, 0x80][..],
            ),
            (
                0x24,
                &[0, 0, 1, 0x42][..],
                &sps::X265_720P[..],
                &[0x26, 1][..],
                &[2, 1, 0x80][..],
            ),
        ] {
            for bounded in [true, false] {
                for tail in [
                    &[][..],
                    &[0x40][..],
                    &[0x40, 0, 0, 1]
                        .iter()
                        .copied()
                        .chain(next.iter().copied())
                        .collect::<Vec<_>>()[..],
                ] {
                    let mut p = Pictures::of_size((65, kind), (1280, 720));
                    let nals = [prefix, size, key, tail].concat();
                    p.queued(Some(1), &unit(0, &nals, bounded));
                    p.queued(Some(2), &unit(1, &[&[0, 0, 1][..], next].concat(), true));
                    if p.found().is_some() {
                        false_proofs.push((kind, bounded, tail.to_vec()));
                    }
                }
            }
        }
        assert!(
            false_proofs.is_empty(),
            "false resize receipts: {false_proofs:?}"
        );
    }

    #[test]
    fn a_new_size_counts_from_a_whole_keyframe_the_ring_kept() {
        let picture = |n, size: &[u8], slice: u8, bounded| {
            let nals = [&[0, 0, 1, 0x67][..], size, &[0, 0, 1, slice, 0x80]].concat();
            unit(n, &nals, bounded)
        };
        let mut p = Pictures::of_size((65, 0x1b), (1280, 720));
        // It joins inside a picture. The old size and a picture that needs an earlier one
        // do not count.
        p.queued(Some(4), &packet(7, false, &[1, 2]));
        p.queued(Some(5), &picture(8, &sps::MPP_1080P, 0x65, true));
        p.queued(Some(6), &picture(9, &sps::MPP_720P, 0x41, true));
        assert_eq!(p.found(), None);
        // The ring refused the middle of this keyframe.
        p.queued(Some(7), &picture(10, &sps::MPP_720P, 0x65, false));
        p.queued(None, &packet(11, false, &[1, 2]));
        p.queued(Some(8), &unit(12, &[0, 0, 1, 0x41, 0x80], false));
        assert_eq!(p.found(), None);
        // Only the start of the next picture shows that this one is complete.
        p.queued(Some(9), &picture(13, &sps::MPP_720P, 0x65, false));
        p.queued(Some(10), &packet(14, false, &[1, 2]));
        assert_eq!(p.found(), None);
        p.queued(Some(11), &unit(15, &[0, 0, 1, 0x41, 0x80], false));
        assert_eq!(p.found(), Some((9, 11)));
    }
    #[test]
    fn a_held_size_needs_a_new_keyframe_after_a_short_replay() {
        let graph = Watch::default();
        graph.state.lock().pictures = Pictures::new(65, false);
        let size = (1280, 720);
        graph.follow(size);
        let ring = crate::engine::catchup::CatchUpRing::new(2000, 8192);
        let queue = |ts: [u8; TS]| {
            let seq = ring.push(&ts, 0).unwrap();
            graph.queued(Some(seq), &ts);
            seq
        };
        let key = [&[0, 0, 1, 0x67][..], &sps::MPP_720P, &[0, 0, 1, 0x65, 0x80]].concat();
        let first = queue(unit(0, &key, false));
        let middle = queue(packet(1, false, &[1, 2]));
        let delta = [0, 0, 1, 0x41, 0x80];
        let last = queue(unit(2, &delta, true));
        assert_eq!(graph.followed(), Some((first, last)));
        ring.commit_sent(first);
        ring.commit_sent(middle);
        assert_eq!(ring.took(first, last), None);
        ring.rewind(1);
        ring.commit_sent(middle);
        ring.commit_sent(last);
        assert_eq!(ring.took(first, last), Some(false));
        graph.follow(size);
        ring.commit_sent(queue(unit(3, &delta, true)));
        assert_eq!(graph.followed(), None);
        let fresh = queue(unit(4, &key, true));
        ring.commit_sent(fresh);
        assert_eq!(graph.followed(), Some((fresh, fresh)));
        assert_eq!(ring.took(fresh, fresh), Some(true));
    }

    #[test]
    fn a_new_h265_size_counts_too() {
        let mut p = Pictures::of_size((65, 0x24), (1280, 720));
        let nals = [&[0, 0, 1, 0x42][..], &sps::X265_720P, &[0x26, 1, 0x80]].concat();
        p.queued(Some(3), &unit(0, &nals, true));
        assert_eq!(p.found(), Some((3, 3)));
    }
    #[test]
    fn a_clock_can_come_before_the_caps_but_never_a_picture() {
        let image = [0, 0, 1, 0x65, 0x80];
        let mut clock = packet(0, false, &[]);
        clock[3..6].copy_from_slice(&[0x20, 183, 0x10]);
        let mut p = Pictures::new(65, false);
        p.group(&clock);
        p.negotiate(true);
        assert!(!p.started(0));
        p.group(&unit(1, &image, true));
        assert!(p.started(0));
        assert_eq!(p.count(), 1);

        let mut early = Pictures::new(65, false);
        early.group(&clock);
        early.group(&unit(1, &image, true));
        early.negotiate(true);
        early.group(&unit(2, &image, true));
        assert!(!early.started(0));
        assert_eq!(early.count(), 0);
    }
    #[test]
    fn aac_headers_continuations_and_gaps_never_finish_a_picture() {
        let mut p = Pictures::new(65, false);
        p.negotiate(true);
        let image = [0, 0, 1, 0x65, 0x80];
        let mut foreign = unit(0, &image, true);
        foreign[2] = 66;
        p.group(&foreign);
        p.group(&unit(0, &[0, 0, 1, 0x67, 0x80, 0, 0, 1, 1, 0x40], true));
        assert!(!p.started(0));
        p.group(&unit(1, &image, false));
        p.group(&unit(3, &image, true));
        assert!(!p.started(0));
        assert_eq!(p.count(), 0);
    }
}
