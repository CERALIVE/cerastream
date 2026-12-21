//! A parser can emit parameter sets with dimensions but no picture. Conversely
//! the first actual picture often carries those sets and the HEADER flag too.
use cerastream_core::preview::framing::nal_units;
use gstreamer as gst;

pub(super) fn aspect(caps: &gst::CapsRef, buffer: &gst::BufferRef) -> Option<super::Size> {
    if buffer.size() == 0
        || buffer
            .flags()
            .intersects(gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED)
    {
        return None;
    }
    let s = caps.structure(0)?;
    match s.name().as_str() {
        "video/x-raw" => {}
        "image/jpeg" => {
            let bytes = buffer.map_readable().ok()?;
            if !bytes.starts_with(&[0xff, 0xd8])
                || !bytes.ends_with(&[0xff, 0xd9])
                || !bytes.windows(2).any(|w| w == [0xff, 0xda])
            {
                return None;
            }
        }
        media @ ("video/x-h264" | "video/x-h265") => {
            let bytes = buffer.map_readable().ok()?;
            if !nal_units(&bytes).iter().any(|nal| {
                if media == "video/x-h264" {
                    nal.len() > 1 && matches!(nal[0] & 31, 1..=5)
                } else {
                    nal.len() > 2 && ((nal[0] >> 1) & 63) < 32
                }
            }) {
                return None;
            }
        }
        _ => return None,
    }
    let width = u32::try_from(s.get::<i32>("width").ok()?).ok()?;
    let height = u32::try_from(s.get::<i32>("height").ok()?).ok()?;
    let par = s
        .get_optional::<gst::Fraction>("pixel-aspect-ratio")
        .ok()?
        .unwrap_or_else(|| gst::Fraction::new(1, 1));
    let w = width.checked_mul(u32::try_from(par.numer()).ok()?)?;
    let h = height.checked_mul(u32::try_from(par.denom()).ok()?)?;
    (w > 0 && h > 0).then_some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_feed_headers_with_valid_dimensions_are_not_a_frame() {
        gst::init().unwrap();
        for (media, header, slice) in [("video/x-h264", 0x67, 0x65), ("video/x-h265", 0x42, 0x26)] {
            let caps = gst::Caps::builder(media)
                .field("width", 1440)
                .field("height", 1080)
                .field("pixel-aspect-ratio", gst::Fraction::new(4, 3))
                .build();
            let mut bytes = vec![0, 0, 0, 1, header, 1, 2, 3];
            assert_eq!(aspect(&caps, &gst::Buffer::from_slice(bytes.clone())), None);
            bytes.extend([0, 0, 1, slice, 1, 2, 3]);
            let mut picture = gst::Buffer::from_slice(bytes);
            picture
                .get_mut()
                .unwrap()
                .set_flags(gst::BufferFlags::HEADER);
            assert_eq!(aspect(&caps, &picture), Some((5760, 3240)));
        }
    }
}
