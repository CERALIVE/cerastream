use super::{boards, layers, BoardId, BoardLayer, Layer};
use crate::HardwareKind;

/// Ordered provider layers. Sealing prevents selection from general layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chain {
    pub board: Option<&'static BoardLayer>,
    pub specific: &'static [&'static Layer],
    pub general: &'static [&'static Layer],
    pub sealed: bool,
}

static RK3588: Chain = Chain {
    board: None,
    specific: &[&layers::rk3588::LAYER, &layers::rockchip_mpp::LAYER],
    general: &[&layers::arm64::LAYER, &layers::generic::LAYER],
    sealed: true,
};
static OPI5PLUS: Chain = Chain {
    board: Some(&boards::opi5plus::LAYER),
    ..RK3588
};
static N100: Chain = Chain {
    board: None,
    specific: &[&layers::n100::LAYER, &layers::intel_qsv::LAYER],
    general: &[&layers::amd64::LAYER, &layers::generic::LAYER],
    sealed: false,
};
static JETSON: Chain = Chain {
    board: None,
    specific: &[&layers::jetson::LAYER, &layers::nvidia_nvmm::LAYER],
    general: &[&layers::arm64::LAYER, &layers::generic::LAYER],
    sealed: false,
};
static GENERIC: Chain = Chain {
    board: None,
    specific: &[],
    general: &[&layers::generic::LAYER],
    sealed: false,
};

/// Select the immutable chain; only RK3588 currently has a board layer.
#[must_use]
pub fn chain_for(kind: HardwareKind, board: Option<BoardId>) -> &'static Chain {
    match (kind, board) {
        (HardwareKind::Rk3588, Some(BoardId::OrangePi5Plus)) => &OPI5PLUS,
        (HardwareKind::Rk3588, None) => &RK3588,
        (HardwareKind::N100, _) => &N100,
        (HardwareKind::Jetson, _) => &JETSON,
        (HardwareKind::Generic, _) => &GENERIC,
    }
}
