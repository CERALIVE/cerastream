//! Closing a program microphone.

use super::*;

impl ProgramAudioBranch {
    /// Close the capture for good: neither `select` nor `rebuild` reopens it.
    pub(in crate::engine) fn release(&mut self) {
        self.released = true;
        let _ = close_capture(&self.source, self.device.release(), &self.device.safety);
        if let Some(bridge) = self.capture_bridge.take() {
            let _ = close_capture(&bridge, self.device.release(), &self.device.safety);
        }
    }
}

impl Drop for ProgramAudioBranch {
    fn drop(&mut self) {
        self.release();
    }
}
