use gstreamer as gst;

use super::capture_gap::{duration, LossTiming, PROGRAM_BPF, PROGRAM_RATE};

#[derive(Default)]
pub(super) struct ProgramOutput {
    frames: u64,
    gap: gst::ClockTime,
}

impl ProgramOutput {
    pub(super) fn stamp(
        &mut self,
        buffer: &mut gst::Buffer,
        timing: &mut LossTiming,
        frames: u64,
    ) -> Result<Vec<gst::Buffer>, gst::glib::BoolError> {
        let source_pts = buffer
            .pts()
            .ok_or_else(|| gst::glib::bool_error!("ALSA resampled PCM has no sample timestamp"))?;
        let origin = timing.origin().ok_or_else(|| {
            gst::glib::bool_error!("ALSA PCM arrived before its capture clock was anchored")
        })?;
        let mut parts = Vec::new();
        let mut begin = 0;
        let mut discont = buffer.flags().contains(gst::BufferFlags::DISCONT);
        while let Some((position, gap)) = timing.next_gap(source_pts, frames) {
            if position > begin {
                let mut head = slice(buffer, begin, position)?;
                self.write(head.make_mut(), origin, position - begin, discont);
                parts.push(head);
                begin = position;
            }
            self.gap += gap;
            discont = true;
        }
        if parts.is_empty() {
            self.write(buffer.make_mut(), origin, frames, discont);
        } else {
            let mut tail = slice(buffer, begin, frames)?;
            self.write(tail.make_mut(), origin, frames - begin, discont);
            parts.push(tail);
        }
        Ok(parts)
    }

    fn write(
        &mut self,
        buffer: &mut gst::BufferRef,
        origin: gst::ClockTime,
        frames: u64,
        discont: bool,
    ) {
        let start = duration(self.frames, PROGRAM_RATE);
        buffer.set_pts(origin + self.gap + start);
        buffer.set_dts(gst::ClockTime::NONE);
        buffer.set_offset(self.frames);
        self.frames += frames;
        buffer.set_offset_end(self.frames);
        buffer.set_duration(duration(self.frames, PROGRAM_RATE) - start);
        buffer.unset_flags(gst::BufferFlags::DISCONT);
        if discont {
            buffer.set_flags(gst::BufferFlags::DISCONT);
        }
    }
}

fn slice(
    buffer: &gst::BufferRef,
    start: u64,
    end: u64,
) -> Result<gst::Buffer, gst::glib::BoolError> {
    buffer.copy_region(
        gst::BufferCopyFlags::FLAGS | gst::BufferCopyFlags::MEMORY,
        start as usize * PROGRAM_BPF..end as usize * PROGRAM_BPF,
    )
}
