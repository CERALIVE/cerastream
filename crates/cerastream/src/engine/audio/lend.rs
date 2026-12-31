//! Closing a program microphone.

use super::*;

pub(super) fn close_capture(
    element: &impl IsA<gst::Element>,
    device: &ResolvedAudioDevice,
) -> Result<(), EngineError> {
    if let Some(release) = device.release() {
        if !release.close(element) {
            return Err(EngineError::Internal(
                "verified microphone release unconfirmed".into(),
            ));
        }
    } else if let Some(kept) = &device.safety.kept {
        kept.remember_mic(
            element.upcast_ref(),
            device.backend(),
            device.selection(),
            device.target(),
        );
        if !kept.close(element) {
            return Err(audio_device_unavailable(
                device.backend(),
                device.selection(),
            ));
        }
    } else if !device.safety.close(element.upcast_ref()) {
        return Err(EngineError::Internal(
            "microphone release unconfirmed".into(),
        ));
    }
    Ok(())
}

impl ProgramAudioBranch {
    /// Close the capture for good: neither `select` nor `rebuild` reopens it.
    pub(in crate::engine) fn release(&mut self) {
        self.released = true;
        if self.source.parent().is_some() {
            let _ = close_capture(&self.source, &self.device);
        }
        if let Some(bridge) = self.capture_bridge.take() {
            let _ = close_capture(&bridge, &self.device);
        }
    }
}

impl Drop for ProgramAudioBranch {
    fn drop(&mut self) {
        self.release();
    }
}
