//! The picture size a coded stream declares, read from its sequence header. The caps
//! between the encoder and the mux repeat what the encoder says about itself, so they
//! would hide one that kept its old size.

type Size = (u32, u32);

/// Longer than any header this reads. A parser never needs what follows the size.
pub(super) const LONGEST: usize = 256;

/// H.264 profiles whose header also describes the colour format.
const HIGH: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

struct Bits {
    bytes: Vec<u8>,
    at: usize,
}

impl Bits {
    /// Without the bytes that only keep a header from looking like a start code.
    fn new(header: &[u8]) -> Self {
        let mut zeros = 0_u8;
        let kept = header.iter().copied().filter(|&byte| {
            let filler = byte == 3 && zeros >= 2;
            zeros = if byte == 0 {
                zeros.saturating_add(1)
            } else {
                0
            };
            !filler
        });
        Self {
            bytes: kept.collect(),
            at: 0,
        }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = self.bytes.get(self.at / 8)?;
        let bit = (byte >> (7 - self.at % 8)) & 1;
        self.at += 1;
        Some(u32::from(bit))
    }

    /// Past the end, the next read is `None`.
    fn skip(&mut self, bits: usize) {
        self.at += bits;
    }

    /// An Exp-Golomb number.
    fn number(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut value = 1_u32;
        for _ in 0..zeros {
            value = (value << 1) | self.bit()?;
        }
        Some(value - 1)
    }

    /// `size` without the border the header says to leave out, in 4:2:0 units.
    fn cropped(&mut self, (width, height): Size) -> Option<Size> {
        if self.bit()? == 0 {
            return Some((width, height));
        }
        let mut border = || {
            let (first, last) = (self.number()?, self.number()?);
            first.checked_add(last)?.checked_mul(2)
        };
        let (across, down) = (border()?, border()?);
        Some((width.checked_sub(across)?, height.checked_sub(down)?))
    }
}

/// The size in `header`, the bytes after the first one of the NAL unit. `None` for a
/// picture the program encoder does not make: interlaced, not 4:2:0 or with its own
/// scaling lists.
pub(super) fn size(header: &[u8], hevc: bool) -> Option<Size> {
    let bits = Bits::new(header);
    if hevc {
        h265(bits)
    } else {
        h264(bits)
    }
}

fn h264(mut bits: Bits) -> Option<Size> {
    let profile = *bits.bytes.first()?;
    bits.skip(24);
    bits.number()?;
    if HIGH.contains(&profile) {
        if bits.number()? != 1 {
            return None;
        }
        bits.number()?;
        bits.number()?;
        bits.skip(1);
        if bits.bit()? == 1 {
            return None;
        }
    }
    bits.number()?;
    match bits.number()? {
        0 => {
            bits.number()?;
        }
        1 => {
            bits.skip(1);
            bits.number()?;
            bits.number()?;
            for _ in 0..bits.number()? {
                bits.number()?;
            }
        }
        _ => {}
    }
    bits.number()?;
    bits.skip(1);
    let mut blocks = || bits.number()?.checked_add(1)?.checked_mul(16);
    let size = (blocks()?, blocks()?);
    let progressive = bits.bit()? == 1;
    bits.skip(1);
    bits.cropped(size).filter(|_| progressive)
}

fn h265(mut bits: Bits) -> Option<Size> {
    bits.skip(8 + 4);
    let layers = (bits.bit()? << 2) | (bits.bit()? << 1) | bits.bit()?;
    // The nesting flag, then the general profile, tier and level.
    bits.skip(1 + 96);
    let mut described = Vec::new();
    for _ in 0..layers {
        described.push((bits.bit()?, bits.bit()?));
    }
    if layers > 0 {
        bits.skip(2 * (8 - described.len()));
    }
    for (profile, level) in described {
        bits.skip(if profile == 1 { 88 } else { 0 });
        bits.skip(if level == 1 { 8 } else { 0 });
    }
    bits.number()?;
    if bits.number()? != 1 {
        return None;
    }
    let size = (bits.number()?, bits.number()?);
    bits.cropped(size)
}

// From a ROCK 5B+ recording, encoded by libmpp.
#[cfg(test)]
pub(super) const MPP_1080P: [u8; 31] = [
    0x64, 0x00, 0x28, 0xac, 0x1b, 0x1a, 0xa0, 0x78, 0x02, 0x27, 0xe5, 0x9a, 0x80, 0x80, 0x80, 0xa0,
    0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x07, 0x91, 0xe1, 0x00, 0x85, 0x40, 0x00, 0x00,
];
#[cfg(test)]
pub(super) const MPP_720P: [u8; 28] = [
    0x64, 0x00, 0x28, 0xac, 0x1b, 0x1a, 0xa0, 0x50, 0x05, 0xba, 0x6a, 0x02, 0x02, 0x02, 0x80, 0x00,
    0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x1e, 0x47, 0x84, 0x02, 0x15, 0x00,
];
#[cfg(test)]
pub(super) const X265_720P: [u8; 42] = [
    0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
    0x5d, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0x80, 0x40, 0x00, 0x00,
    0xfa, 0x00, 0x00, 0x17, 0x70, 0x02, 0x00, 0x00, 0x00, 0x01,
];

#[cfg(test)]
mod tests {
    use super::{size, MPP_1080P, MPP_720P, X265_720P};

    #[test]
    fn a_sequence_header_gives_the_size_a_viewer_sees() {
        assert_eq!(size(&MPP_1080P, false), Some((1920, 1080)));
        assert_eq!(size(&MPP_720P, false), Some((1280, 720)));
        assert_eq!(size(&X265_720P, true), Some((1280, 720)));
    }

    #[test]
    fn a_cut_off_header_gives_no_size() {
        for (header, hevc, whole) in [(&MPP_1080P[..], false, 11), (&X265_720P[..], true, 23)] {
            assert!(size(&header[..whole], hevc).is_some());
            for end in 0..whole {
                assert_eq!(size(&header[..end], hevc), None, "{end} bytes");
            }
        }
    }
}
