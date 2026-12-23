//! jpegparse infers field mode from the first SOF and errors on a bad one.
//! Keep that state pristine until one whole camera picture matches input caps.

use super::{gst, GraphError};
use gst::prelude::*;
use parking_lot::Mutex;

// Limit retained fragments, not the size of a complete camera buffer.
const MAX_PENDING: usize = 32 * 1024 * 1024;

struct Pending {
    header: gst::Buffer,
    bytes: Vec<u8>,
    reader: Reader,
}

pub(super) fn guard_open(parser: &gst::Element) -> Result<(), GraphError> {
    let failed = || GraphError::ElementPreflight {
        factory: "jpegparse".into(),
    };
    let sink = parser.static_pad("sink").ok_or_else(failed)?;
    let pending = Mutex::new(None);
    sink.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let expected = pad.current_caps().and_then(|caps| {
            let s = caps.structure(0)?;
            Some((s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?))
        });
        let mut pending = pending.lock();
        let (Some(buffer), Some(expected)) = (info.buffer_mut(), expected) else {
            *pending = None;
            return gst::PadProbeReturn::Drop;
        };
        if accept(&mut pending, buffer, expected) {
            gst::PadProbeReturn::Remove
        } else {
            gst::PadProbeReturn::Drop
        }
    })
    .ok_or_else(failed)?;
    Ok(())
}

fn accept(pending: &mut Option<Pending>, buffer: &mut gst::Buffer, expected: (i32, i32)) -> bool {
    let previous = pending.take();
    if buffer
        .flags()
        .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP)
    {
        return false;
    }
    let Ok(data) = buffer.map_readable() else {
        return false;
    };
    if let Some(mut frame) = previous.filter(|p| {
        !buffer.flags().contains(gst::BufferFlags::DISCONT)
            && data.len() <= MAX_PENDING - p.bytes.len()
    }) {
        frame.bytes.extend_from_slice(&data);
        match frame.reader.advance(&frame.bytes, expected) {
            Picture::Complete => {
                drop(data);
                frame
                    .header
                    .make_mut()
                    .append_memory(gst::Memory::from_mut_slice(frame.bytes));
                *buffer = frame.header;
                return true;
            }
            Picture::Partial => {
                // A fragment can begin with a thumbnail's SOI inside APP1.
                // Only abandon an unfinished segment for a complete matching
                // replacement, not for the marker alone.
                if frame.reader.at < frame.bytes.len()
                    && data.starts_with(&[0xff, 0xd8])
                    && matches!(
                        Reader::default().advance(&data, expected),
                        Picture::Complete
                    )
                {
                    return true;
                }
                *pending = Some(frame);
                return false;
            }
            Picture::Invalid => {} // Retry this buffer with its own timestamp.
        }
    }
    let mut reader = Reader::default();
    match reader.advance(&data, expected) {
        Picture::Complete => return true,
        Picture::Partial if !data.is_empty() && data.len() <= MAX_PENDING => {
            // Don't pin a buffer in the camera's finite pool across fragments.
            let flags = gst::BufferCopyFlags::FLAGS | gst::BufferCopyFlags::TIMESTAMPS;
            if let Ok(header) = buffer.copy_region(flags, ..) {
                *pending = Some(Pending {
                    header,
                    bytes: data.to_vec(),
                    reader,
                });
            }
        }
        Picture::Partial | Picture::Invalid => {}
    }
    false
}

fn frame_size(marker: u8, header: &[u8]) -> Option<(i32, i32)> {
    let &[precision, h1, h2, w1, w2, count, ref components @ ..] = header else {
        return None;
    };
    let width = u16::from_be_bytes([w1, w2]);
    let height = u16::from_be_bytes([h1, h2]);
    if width == 0
        || height == 0
        || !(2..=16).contains(&precision)
        || (marker == 0xc0 && precision != 8)
        || !(1..=4).contains(&count)
        || components.len() != 3 * usize::from(count)
    {
        return None;
    }
    let (components, _) = components.as_chunks::<3>();
    for (i, &[id, sampling, table]) in components.iter().enumerate() {
        if !(1..=4).contains(&(sampling >> 4))
            || !(1..=4).contains(&(sampling & 15))
            || table >= 4
            || components[..i].iter().any(|prior| prior[0] == id)
        {
            return None;
        }
    }
    Some((width.into(), height.into()))
}

enum Picture {
    Partial,
    Invalid,
    Complete,
}

// Resume at the unfinished marker or entropy byte, never rescan a long prefix.
#[derive(Default)]
struct Reader {
    at: usize,
    size: Option<(i32, i32)>,
    in_scan: bool,
    scan_data: bool,
}

impl Reader {
    fn advance(&mut self, bytes: &[u8], expected: (i32, i32)) -> Picture {
        if self.at == 0 {
            if bytes == [0xff] {
                return Picture::Partial;
            }
            if !bytes.starts_with(&[0xff, 0xd8]) {
                return Picture::Invalid;
            }
            self.at = 2;
        }
        loop {
            let rest = &bytes[self.at..];
            if self.in_scan && rest.first() != Some(&0xff) {
                let n = rest.iter().position(|&b| b == 0xff).unwrap_or(rest.len());
                self.scan_data |= n != 0;
                self.at += n;
            }
            let [0xff, marker, segment @ ..] = &bytes[self.at..] else {
                return if bytes.len() - self.at < 2 {
                    Picture::Partial
                } else {
                    Picture::Invalid
                };
            };
            if *marker == 0xff {
                self.at += 1;
                continue;
            }
            if self.in_scan {
                if *marker == 0 || (self.scan_data && matches!(marker, 0xd0..=0xd7)) {
                    self.scan_data = true;
                    self.at += 2;
                    continue;
                }
                if !self.scan_data {
                    return Picture::Invalid;
                }
                self.in_scan = false;
            }
            // The first EOI ends our decision. Pass the entire suffix to
            // jpegparse, including padding and any following pictures.
            if *marker == 0xd9 {
                return if self.scan_data && self.size == Some(expected) {
                    Picture::Complete
                } else {
                    Picture::Invalid
                };
            }
            if matches!(marker, 0xd0..=0xd8) {
                return Picture::Invalid;
            }
            let Some(&len) = segment.first_chunk::<2>() else {
                return Picture::Partial;
            };
            let length = usize::from(u16::from_be_bytes(len));
            if length < 2 {
                return Picture::Invalid;
            }
            let Some(payload) = segment.get(2..length) else {
                return Picture::Partial;
            };
            match *marker {
                0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf if self.size.is_none() => {
                    self.size = frame_size(*marker, payload);
                    if self.size != Some(expected) {
                        return Picture::Invalid;
                    }
                }
                0xda if self.size.is_some() => {
                    let Some(&count @ 1..=4) = payload.first() else {
                        return Picture::Invalid;
                    };
                    if payload.len() != 4 + 2 * usize::from(count) {
                        return Picture::Invalid;
                    }
                    self.in_scan = true;
                    self.scan_data = false;
                }
                0xc4 | 0xcc | 0xdb | 0xdd | 0xe0..=0xef | 0xfe => {}
                _ => return Picture::Invalid,
            }
            self.at += 2 + length;
        }
    }
}
