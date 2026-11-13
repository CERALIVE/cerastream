use super::{boards::opi5plus, BoardId};
use crate::{Codec, HardwareKind};

/// Historical board measurements, independent of provider selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Qualification {
    Measured { reason: String },
    Untested { reason: String },
}

/// Report only the measurements recorded for this platform, board and codec.
#[must_use]
pub fn qualification(kind: HardwareKind, board: Option<BoardId>, codec: Codec) -> Qualification {
    match (kind, board) {
        (HardwareKind::Rk3588, Some(BoardId::OrangePi5Plus)) => opi5plus::qualification(codec),
        (HardwareKind::Generic | HardwareKind::Jetson | HardwareKind::N100, _)
        | (HardwareKind::Rk3588, None) => Qualification::Untested {
            reason: "board drill todo 36 pending".to_owned(),
        },
    }
}
