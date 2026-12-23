//! jpegparse infers field mode from the first SOF and errors on a bad one.
//! Keep that state pristine until one whole camera picture matches input caps.

use super::{gst, GraphError};
use gst::prelude::*;

pub(super) fn guard_open(parser: &gst::Element) -> Result<(), GraphError> {
    let failed = || GraphError::ElementPreflight {
        factory: "jpegparse".into(),
    };
    let sink = parser.static_pad("sink").ok_or_else(failed)?;
    sink.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
        let picture = info
            .buffer()
            .filter(|b| {
                !b.flags()
                    .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP)
            })
            .and_then(|b| b.map_readable().ok())
            .and_then(|bytes| picture_size(&bytes));
        let expected = pad.current_caps().and_then(|caps| {
            let s = caps.structure(0)?;
            Some((s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?))
        });
        if picture.is_some() && picture == expected {
            gst::PadProbeReturn::Remove
        } else {
            gst::PadProbeReturn::Drop
        }
    })
    .ok_or_else(failed)?;
    Ok(())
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

// One V4L2 buffer, no accumulation. Only entropy-coded data permits stuffed
// bytes and restarts. In particular an APP thumbnail is not another SOF.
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
            return size.filter(|_| scanned && segment.iter().all(|b| matches!(b, 0 | 0xff)));
        }
        let length = usize::from(u16::from_be_bytes(segment.first_chunk::<2>().copied()?));
        let payload = segment.get(2..length)?;
        rest = &segment[length..];
        match marker {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf if size.is_none() => {
                size = Some(frame_size(marker, payload)?);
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

fn after_scan(mut data: &[u8]) -> Option<&[u8]> {
    let mut nonempty = false;
    loop {
        let n = data.iter().position(|&b| b == 0xff)?;
        nonempty |= n != 0;
        data = &data[n..];
        match data.get(1)? {
            0x00 => nonempty = true,
            0xd0..=0xd7 if nonempty => {}
            0xff => {
                data = &data[1..];
                continue;
            }
            _ => return nonempty.then_some(data),
        }
        data = &data[2..];
    }
}
