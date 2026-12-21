//! Each MSE viewer owns one playback clock for the lifetime of its decoder.
//! A fresh muxer counts from zero, and a late viewer can join mid-fragment
//! sequence. Append only the samples actually sent, in track ticks.

use super::payload;

#[derive(Default)]
pub(in crate::preview) struct Timeline {
    next: u64,
}

impl Timeline {
    // mp4mux emits one video track and one run per fragment. Only patch tfdt
    // in this viewer's copy. Neither the shared muxer nor mdat is modified.
    pub(in crate::preview) fn stamp(&mut self, segment: &mut [u8]) -> Option<()> {
        let moof = payload(segment, b"moof")?;
        let fragment = &mut segment[moof];
        let traf = payload(fragment, b"traf")?;
        let track = &mut fragment[traf];
        let duration = run_duration(track)?;
        let next = self.next.checked_add(duration)?;
        let tfdt = payload(track, b"tfdt")?;
        let time = &mut track[tfdt];
        match time.first()? {
            0 => time
                .get_mut(4..8)?
                .copy_from_slice(&u32::try_from(self.next).ok()?.to_be_bytes()),
            1 => time
                .get_mut(4..12)?
                .copy_from_slice(&self.next.to_be_bytes()),
            _ => return None,
        }
        self.next = next;
        Some(())
    }
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn run_duration(track: &[u8]) -> Option<u64> {
    let run = &track[payload(track, b"trun")?];
    let flags = word(run, 0)?;
    let count = word(run, 4)?;
    if count == 0 {
        return None;
    }
    if flags & 0x100 == 0 {
        // A uniform run can put the duration in tfhd, after the optional
        // base data offset (8 bytes) and sample description index (4).
        let header = &track[payload(track, b"tfhd")?];
        let fields = word(header, 0)?;
        if fields & 8 == 0 {
            return None;
        }
        let offset = 8 + 8 * usize::from(fields & 1 != 0) + 4 * usize::from(fields & 2 != 0);
        let duration = word(header, offset)?;
        return (duration != 0).then(|| u64::from(duration) * u64::from(count));
    }

    // Optional data offset and first-sample flags precede the table. Duration
    // comes first in each row, before size, flags and composition offset.
    let start = 8 + 4 * (flags & 0x005).count_ones() as usize;
    let stride = 4 * (flags & 0xf00).count_ones() as usize;
    let samples = run.get(start..)?;
    if samples.len() != (count as usize).checked_mul(stride)? {
        return None;
    }
    samples.chunks_exact(stride).try_fold(0u64, |sum, sample| {
        let duration = word(sample, 0)?;
        (duration != 0).then(|| sum + u64::from(duration))
    })
}
