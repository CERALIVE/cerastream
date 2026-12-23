//! jpegparse infers field mode from the first SOF and errors on a bad one.
//! Keep that state pristine until one whole camera picture matches input caps.

use super::{gst, GraphError};
use gst::prelude::*;
use parking_lot::Mutex;

#[cfg(test)]
mod tests;

// Limit retained fragments, not the size of a complete camera buffer.
const MAX_PENDING: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct Opening {
    bytes: Vec<u8>,
    reader: Reader,
    first: Option<gst::Buffer>,
    trailing_ff: Option<gst::Buffer>,
}

pub(super) fn guard_open(parser: &gst::Element) -> Result<(), GraphError> {
    let failed = || GraphError::ElementPreflight {
        factory: "jpegparse".into(),
    };
    let sink = parser.static_pad("sink").ok_or_else(failed)?;
    let pending = Mutex::new(Opening::default());
    sink.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let expected = pad.current_caps().and_then(|caps| {
            let s = caps.structure(0)?;
            Some((s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?))
        });
        let mut pending = pending.lock();
        let (Some(buffer), Some(expected)) = (info.buffer_mut(), expected) else {
            *pending = Opening::default();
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

fn accept(open: &mut Opening, buffer: &mut gst::Buffer, expected: (i32, i32)) -> bool {
    if buffer.flags().contains(gst::BufferFlags::DISCONT)
        || buffer.size() > MAX_PENDING - open.bytes.len()
    {
        *open = Opening::default();
    }
    if buffer
        .flags()
        .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP)
    {
        *open = Opening::default();
        return false;
    }
    if buffer.size() == 0 {
        return false;
    }
    let Ok(data) = buffer.map_readable() else {
        *open = Opening::default();
        return false;
    };
    let old = open.bytes.len();
    let bytes = if old == 0 {
        data.as_slice()
    } else {
        open.bytes.extend_from_slice(&data);
        &open.bytes
    };
    let complete = open.reader.advance(bytes, expected);
    if complete && open.reader.start == Some(old) {
        return true; // Usual whole-buffer path: pass the original memory.
    }

    // An SOI can begin in this buffer, at the previous buffer's final FF,
    // or in the retained picture. Keep timing only, never a camera pool slot.
    let header = || {
        buffer
            .copy_region(
                gst::BufferCopyFlags::FLAGS | gst::BufferCopyFlags::TIMESTAMPS,
                ..,
            )
            .ok()
    };
    open.first = match open.reader.start {
        Some(start) if start >= old => header(),
        Some(start) if start + 1 == old => open.trailing_ff.take(),
        Some(_) => open.first.take(),
        None => None,
    };
    let keep = open.reader.start.unwrap_or(open.reader.at);
    if !complete && bytes.len() - keep > MAX_PENDING {
        *open = Opening::default();
        return false;
    }
    open.trailing_ff = if bytes[open.reader.at..] == [0xff] {
        header()
    } else {
        None
    };
    if old == 0 {
        open.bytes.extend_from_slice(&data[keep..]);
    } else {
        open.bytes.drain(..keep);
    }
    open.reader.at -= keep;
    open.reader.start = open.reader.start.map(|_| 0);
    if complete {
        drop(data);
        let Some(mut first) = open.first.take() else {
            *open = Opening::default();
            return false;
        };
        first
            .make_mut()
            .append_memory(gst::Memory::from_mut_slice(std::mem::take(&mut open.bytes)));
        *buffer = first;
    }
    complete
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

// Rejection clears the candidate, not the marker cursor. Even a rejected
// picture can contain a complete JPEG thumbnail in a length-delimited APP.
#[derive(Default)]
struct Reader {
    at: usize,
    start: Option<usize>,
    inside: bool,
    size: Option<(i32, i32)>,
    in_scan: bool,
    scan_data: bool,
}

impl Reader {
    fn advance(&mut self, bytes: &[u8], expected: (i32, i32)) -> bool {
        loop {
            let rest = &bytes[self.at..];
            let n = rest.iter().position(|&b| b == 0xff).unwrap_or(rest.len());
            if n != 0 {
                if self.in_scan {
                    self.scan_data = true;
                } else {
                    self.start = None;
                }
            }
            self.at += n;
            let [0xff, marker, segment @ ..] = &bytes[self.at..] else {
                return false;
            };
            if *marker == 0xff {
                self.at += 1;
                continue;
            }
            if *marker == 0xd8 {
                *self = Self {
                    start: Some(self.at),
                    at: self.at + 2,
                    inside: true,
                    ..Self::default()
                };
                continue;
            }
            // Capture can start mid-picture. Even before the first SOI,
            // skip APP and comment payloads by length, including thumbnails.
            if !self.inside && !matches!(marker, 0xe0..=0xef | 0xfe) {
                self.at += 2;
                continue;
            }
            if self.in_scan {
                if *marker == 0 || (self.scan_data && matches!(marker, 0xd0..=0xd7)) {
                    self.scan_data = true;
                    self.at += 2;
                    continue;
                }
                if !self.scan_data {
                    self.start = None;
                }
                self.in_scan = false;
            }
            // The first EOI ends our decision. Pass the entire suffix to
            // jpegparse, including padding and any following pictures.
            if *marker == 0xd9 {
                if self.start.is_some() && self.scan_data && self.size == Some(expected) {
                    return true;
                }
                *self = Self {
                    at: self.at + 2,
                    ..Self::default()
                };
                continue;
            }
            if matches!(marker, 0 | 1 | 0xd0..=0xd7) {
                self.start = None;
                self.at += 2;
                continue;
            }
            let Some(&len) = segment.first_chunk::<2>() else {
                return false;
            };
            let length = usize::from(u16::from_be_bytes(len));
            if length < 2 {
                self.start = None;
                self.at += 4;
                continue;
            }
            let Some(payload) = segment.get(2..length) else {
                return false;
            };
            match *marker {
                0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf if self.size.is_none() => {
                    self.size = frame_size(*marker, payload);
                    if self.size != Some(expected) {
                        self.start = None;
                    }
                }
                0xda if self.size.is_some() => {
                    let valid = matches!(payload.first(), Some(&count @ 1..=4)
                        if payload.len() == 4 + 2 * usize::from(count));
                    if !valid {
                        self.start = None;
                    }
                    self.in_scan = true;
                    self.scan_data = false;
                }
                0xc4 | 0xcc | 0xdb | 0xdd | 0xe0..=0xef | 0xfe => {}
                _ => self.start = None,
            }
            self.at += 2 + length;
        }
    }
}
