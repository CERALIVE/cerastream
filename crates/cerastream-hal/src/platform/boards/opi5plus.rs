use super::super::{BoardLayer, Qualification};
use crate::Codec;

/// Board-only policy; measured qualification rows are not part of selection.
pub static LAYER: BoardLayer = BoardLayer {
    id: "opi5plus",
    quirks: &[],
};

pub(in crate::platform) fn qualification(codec: Codec) -> Qualification {
    let profile = match codec {
        Codec::H264 => "H.264 High",
        Codec::H265 => "H.265 Main",
    };
    Qualification::Measured {
        reason: format!(
            "OPi 5 Plus: Sony FX30/snps_hdmirx NV16 -> NV12, {profile} 8-bit, \
             3840x2160@60000/1001; 31-minute independent decode PASS (item 28); \
             harness TIMEOUT/124; 60/1 and other boards untested"
        ),
    }
}
