//! How a capture leg is reconciled to the caps the input switch shares.
//!
//! Capture normalization is a platform policy because a software conversion at
//! 4K60 can miss the capture rate by an order of magnitude. RK3588 therefore
//! declares only silicon-backed alternatives; portable profiles keep software
//! I420 normalization.

/// Memory supplied to the capture converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureInputMemory {
    SystemMemory,
    DmaBuf,
}

/// Converter output handed to the shared encoder path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOutput {
    I420SystemMemory,
    Nv12DmaBuf,
}

/// One complete capture-normalization path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureNormalization {
    /// Portable software conversion. Hardware profiles must not use this as a
    /// fallback when their required silicon converter is unavailable.
    Software {
        element: &'static str,
        input_memory: CaptureInputMemory,
        output: CaptureOutput,
    },
    /// The librga-backed `rgaconvert` island path.
    Rga {
        element: &'static str,
        input_memory: CaptureInputMemory,
        output: CaptureOutput,
    },
    /// The pre-island mainline RGA2 V4L2 M2M path.
    V4l2Rga2 {
        driver: &'static str,
        card: &'static str,
        input_memory: CaptureInputMemory,
        output: CaptureOutput,
    },
}

impl CaptureNormalization {
    pub const SOFTWARE_I420: Self = Self::Software {
        element: "videoconvert",
        input_memory: CaptureInputMemory::SystemMemory,
        output: CaptureOutput::I420SystemMemory,
    };

    pub const RK3588_RGA2: Self = Self::V4l2Rga2 {
        driver: "rockchip-rga",
        card: "rga2",
        input_memory: CaptureInputMemory::DmaBuf,
        output: CaptureOutput::Nv12DmaBuf,
    };

    #[must_use]
    pub const fn input_memory(self) -> CaptureInputMemory {
        match self {
            Self::Software { input_memory, .. }
            | Self::Rga { input_memory, .. }
            | Self::V4l2Rga2 { input_memory, .. } => input_memory,
        }
    }

    #[must_use]
    pub const fn output(self) -> CaptureOutput {
        match self {
            Self::Software { output, .. }
            | Self::Rga { output, .. }
            | Self::V4l2Rga2 { output, .. } => output,
        }
    }

    #[must_use]
    pub const fn converter_properties(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Software { .. } | Self::Rga { .. } => &[],
            Self::V4l2Rga2 { .. } => &[
                ("output-io-mode", "dmabuf-import"),
                ("capture-io-mode", "dmabuf"),
            ],
        }
    }

    #[must_use]
    pub const fn source_io_mode(self) -> Option<&'static str> {
        match self.input_memory() {
            CaptureInputMemory::SystemMemory => None,
            CaptureInputMemory::DmaBuf => Some("dmabuf"),
        }
    }

    #[must_use]
    pub const fn format(self) -> &'static str {
        match self.output() {
            CaptureOutput::I420SystemMemory => "I420",
            CaptureOutput::Nv12DmaBuf => "NV12",
        }
    }

    #[must_use]
    pub const fn feeds_encoder_natively(self) -> bool {
        matches!(self.output(), CaptureOutput::Nv12DmaBuf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_software_default_states_no_memory_contract() {
        let normalization = CaptureNormalization::SOFTWARE_I420;
        assert!(normalization.converter_properties().is_empty());
        assert_eq!(normalization.source_io_mode(), None);
        assert!(!normalization.feeds_encoder_natively());
    }

    #[test]
    fn rk3588_paths_are_both_dmabuf_to_nv12() {
        for normalization in [
            CaptureNormalization::Rga {
                element: "rgaconvert",
                input_memory: CaptureInputMemory::DmaBuf,
                output: CaptureOutput::Nv12DmaBuf,
            },
            CaptureNormalization::RK3588_RGA2,
        ] {
            assert_eq!(normalization.source_io_mode(), Some("dmabuf"));
            assert_eq!(normalization.format(), "NV12");
            assert!(normalization.feeds_encoder_natively());
        }
    }
}
