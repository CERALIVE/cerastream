//! One bounded observer of the local program, not a decoder or a delivery counter.
use super::launch_watch::Watch;
use cerastream_core::graph::VideoCodec;
use cerastream_ipc::EngineError;
use gstreamer::{self as gst, prelude::*};
use std::sync::{atomic::Ordering, Arc};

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
        Some(())
    }

    fn packet(&mut self, ts: &[u8]) -> Option<()> {
        if ts[0] != 0x47 {
            return None;
        }
        if (u16::from_be_bytes([ts[1], ts[2]]) & 0x1fff) != self.pid {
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
    slice: bool,
}

impl Unit {
    fn scan(&mut self, b: u8, hevc: bool) -> Option<()> {
        if self.header == 1 {
            if b & 0x80 != 0 {
                return None;
            }
            self.vcl = if hevc {
                (b >> 1) & 63 <= 31
            } else {
                matches!(b & 31, 1 | 2 | 5)
            };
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
