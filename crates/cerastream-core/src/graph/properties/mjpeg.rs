use super::{gst, GraphError};
use gst::prelude::*;

pub(super) fn guard_open(source: &gst::Element) -> Result<(), GraphError> {
    let failed = || GraphError::ElementPreflight {
        factory: "v4l2src".into(),
    };
    let src = source.static_pad("src").ok_or_else(failed)?;
    src.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
        let caps = pad.current_caps();
        let Some(input) = caps.as_ref().and_then(|c| c.structure(0)) else {
            return gst::PadProbeReturn::Drop;
        };
        if input.name() != "image/jpeg" {
            return gst::PadProbeReturn::Remove;
        }
        let size = info
            .buffer()
            .filter(|b| {
                !b.flags()
                    .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP)
            })
            .and_then(|b| b.map_readable().ok())
            .and_then(|bytes| picture_size(&bytes));
        if size.is_some_and(|(w, h)| {
            input.get::<i32>("width").ok() == Some(w) && input.get::<i32>("height").ok() == Some(h)
        }) {
            gst::PadProbeReturn::Remove
        } else {
            gst::PadProbeReturn::Drop
        }
    })
    .ok_or_else(failed)?;
    Ok(())
}

fn picture_size(bytes: &[u8]) -> Option<(i32, i32)> {
    let mut rest = bytes.strip_prefix(&[0xff, 0xd8])?;
    let mut size = None;
    let mut scanned = false;
    loop {
        rest = rest.strip_prefix(&[0xff])?;
        while rest.first() == Some(&0xff) {
            rest = &rest[1..];
        }
        let (&marker, segment) = rest.split_first()?;
        if marker == 0xd9 {
            return size.filter(|_| scanned && !segment.windows(2).any(|p| p == [0xff, 0xd8]));
        }
        let len = usize::from(u16::from_be_bytes(*segment.first_chunk()?));
        let payload = segment.get(2..len)?;
        rest = &segment[len..];
        match marker {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf if size.is_none() => {
                let &[bits, h1, h2, w1, w2, count, ref records @ ..] = payload else {
                    return None;
                };
                let width = u16::from_be_bytes([w1, w2]);
                let height = u16::from_be_bytes([h1, h2]);
                let (components, tail) = records.as_chunks::<3>();
                if width == 0
                    || height == 0
                    || !(2..=16).contains(&bits)
                    || (marker == 0xc0 && bits != 8)
                    || !(1..=4).contains(&count)
                    || components.len() != usize::from(count)
                    || !tail.is_empty()
                {
                    return None;
                }
                for (i, &[id, sampling, table]) in components.iter().enumerate() {
                    if !(1..=4).contains(&(sampling >> 4))
                        || !(1..=4).contains(&(sampling & 15))
                        || table >= 4
                        || components[..i].iter().any(|c| c[0] == id)
                    {
                        return None;
                    }
                }
                size = Some((i32::from(width), i32::from(height)));
            }
            0xda if size.is_some() => {
                let &count @ 1..=4 = payload.first()? else {
                    return None;
                };
                if payload.len() != 4 + 2 * usize::from(count) {
                    return None;
                }
                rest = after_scan(rest)?;
                scanned = true;
            }
            0xc4 | 0xcc | 0xdb | 0xdd | 0xe0..=0xef | 0xfe => {}
            _ => return None,
        }
    }
}

fn after_scan(mut bytes: &[u8]) -> Option<&[u8]> {
    let mut nonempty = false;
    loop {
        let n = bytes.iter().position(|&b| b == 0xff)?;
        nonempty |= n > 0;
        bytes = &bytes[n..];
        match bytes.get(1)? {
            0x00 => nonempty = true,
            0xd0..=0xd7 if nonempty => {}
            0xff => {
                bytes = &bytes[1..];
                continue;
            }
            _ => return nonempty.then_some(bytes),
        }
        bytes = &bytes[2..];
    }
}
