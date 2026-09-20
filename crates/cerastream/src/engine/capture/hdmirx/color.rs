use cerastream_ipc::error::CaptureCause;
use gstreamer_video::{
    VideoColorMatrix as Matrix, VideoColorPrimaries as Primaries, VideoColorRange as Range,
    VideoColorimetry, VideoTransferFunction as Transfer,
};

/// The four VIDIOC_G_FMT color fields, before resolving V4L2 DEFAULT values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Colorimetry {
    pub colorspace: u32,
    pub ycbcr_enc: u32,
    pub xfer_func: u32,
    pub quantization: u32,
}

impl Colorimetry {
    pub(super) fn caps_colors(
        self,
        input: &str,
        output: &str,
        height: u32,
    ) -> Result<(String, String), CaptureCause> {
        let rgb = input == "BGR";
        let space = match self.colorspace {
            0 if rgb => 8,
            0 if height <= 576 => 1,
            0 => 3,
            explicit => explicit,
        };
        let primaries = match space {
            1 => Primaries::Smpte170m,
            2 => Primaries::Smpte240m,
            3 | 7 | 8 => Primaries::Bt709,
            5 => Primaries::Bt470m,
            6 => Primaries::Bt470bg,
            10 => Primaries::Bt2020,
            _ => return Err(CaptureCause::UnsupportedFormat),
        };
        let encoding = match self.ycbcr_enc {
            0 => match space {
                3 => 2,
                2 => 8,
                10 => 6,
                _ => 1,
            },
            explicit => explicit,
        };
        let yuv_matrix = match encoding {
            1 | 3 | 5 => Matrix::Bt601,
            2 | 4 => Matrix::Bt709,
            6 => Matrix::Bt2020,
            8 => Matrix::Smpte240m,
            // Constant-luminance BT.2020 and HDR have no supported SDR CSC contract.
            _ => return Err(CaptureCause::UnsupportedFormat),
        };
        let transfer = match self.xfer_func {
            0 => match space {
                7 | 8 => Transfer::Srgb,
                2 => Transfer::Smpte240m,
                _ => Transfer::Bt709,
            },
            1 => Transfer::Bt709,
            2 => Transfer::Srgb,
            4 => Transfer::Smpte240m,
            5 => Transfer::Gamma10,
            _ => return Err(CaptureCause::UnsupportedFormat),
        };
        let range = match self.quantization {
            0 if rgb || space == 7 => Range::Range0_255,
            0 | 2 => Range::Range16_235,
            1 => Range::Range0_255,
            _ => return Err(CaptureCause::UnsupportedFormat),
        };
        let input_matrix = if rgb { Matrix::Rgb } else { yuv_matrix };
        // The input range describes what the receiver delivers; the OUTPUT range
        // is a claim about what the converter will WRITE, and librga has no
        // limited-range RGB destination — every YUV->RGB mode it offers writes
        // 0-255. Reusing the source range here emitted `colorimetry=2:1:5:1` on
        // the one caps with an RGB target (the composition SECONDARY leg's BGRA),
        // which rgaconvert refuses on real RK3588 hardware: "negotiated matrix or
        // range is unsupported by librga CSC", not-negotiated. That was F2.
        let (output_matrix, output_range) = match output {
            "NV12" => (yuv_matrix, range),
            "BGRA" => (Matrix::Rgb, Range::Range0_255),
            _ => return Err(CaptureCause::UnsupportedFormat),
        };
        Ok((
            VideoColorimetry::new(range, input_matrix, transfer, primaries).to_string(),
            VideoColorimetry::new(output_range, output_matrix, transfer, primaries).to_string(),
        ))
    }
}
