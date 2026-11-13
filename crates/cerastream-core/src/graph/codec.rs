//! Elementary-stream identity shared by graph assembly and engine reporting.

use super::spec::VideoCodec;

/// Parser, caps media type and wire identity for one elementary video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoCodecInfo {
    pub parser_factory: &'static str,
    pub media_type: &'static str,
    pub wire_token: &'static str,
}

const H264: VideoCodecInfo = VideoCodecInfo {
    parser_factory: "h264parse",
    media_type: "video/x-h264",
    wire_token: "h264",
};

const H265: VideoCodecInfo = VideoCodecInfo {
    parser_factory: "h265parse",
    media_type: "video/x-h265",
    wire_token: "h265",
};

impl VideoCodec {
    /// Elementary-stream identity; forced x264 still produces H.264.
    #[must_use]
    pub const fn info(self) -> &'static VideoCodecInfo {
        match self {
            Self::X264 | Self::H264 => &H264,
            Self::H265 => &H265,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_codec_keeps_its_exact_parser_factory() {
        for (codec, expected) in [
            (VideoCodec::X264, "h264parse"),
            (VideoCodec::H264, "h264parse"),
            (VideoCodec::H265, "h265parse"),
        ] {
            assert_eq!(codec.info().parser_factory, expected, "{codec:?}");
        }
    }

    #[test]
    fn every_codec_keeps_its_exact_media_type() {
        for (codec, expected) in [
            (VideoCodec::X264, "video/x-h264"),
            (VideoCodec::H264, "video/x-h264"),
            (VideoCodec::H265, "video/x-h265"),
        ] {
            assert_eq!(codec.info().media_type, expected, "{codec:?}");
        }
    }

    #[test]
    fn every_codec_keeps_its_exact_wire_token() {
        for (codec, expected) in [
            (VideoCodec::X264, "h264"),
            (VideoCodec::H264, "h264"),
            (VideoCodec::H265, "h265"),
        ] {
            assert_eq!(codec.info().wire_token, expected, "{codec:?}");
        }
    }
}
