use super::{chain_for, resolve, BoardId, Chain, Decl, Provider, Quirk, Resolution, Slot};
use crate::HardwareKind;

/// A session's immutable platform identity and selected layer chain.
#[derive(Debug, Clone, Copy)]
pub struct PlatformPlan {
    pub kind: HardwareKind,
    pub board: Option<BoardId>,
    chain: &'static Chain,
}

impl PlatformPlan {
    #[must_use]
    pub fn new(kind: HardwareKind) -> Self {
        Self::with_board(kind, None)
    }

    #[must_use]
    pub fn with_board(kind: HardwareKind, board: Option<BoardId>) -> Self {
        Self {
            kind,
            board,
            chain: chain_for(kind, board),
        }
    }

    /// Construct a plan from a caller-owned static policy, without registration.
    #[must_use]
    pub const fn from_chain(kind: HardwareKind, chain: &'static Chain) -> Self {
        Self {
            kind,
            board: None,
            chain,
        }
    }

    #[must_use]
    pub const fn sealed(self) -> bool {
        self.chain.sealed
    }

    #[must_use]
    pub fn quirk(self, quirk: Quirk) -> bool {
        self.chain
            .board
            .is_some_and(|board| board.quirks.contains(&quirk))
            || self
                .chain
                .specific
                .iter()
                .chain(self.chain.general)
                .any(|layer| layer.quirks.contains(&quirk))
    }

    /// Preserve the HAL refusal; the engine owns conversion to its wire error.
    pub fn provider(self, slot: Slot) -> Result<&'static Provider, Resolution> {
        match resolve(self.chain, slot) {
            Resolution::Selected { provider, .. } => Ok(provider),
            unsupported @ Resolution::Unsupported { .. } => Err(unsupported),
        }
    }

    #[must_use]
    pub fn from_specific(self, slot: Slot) -> bool {
        self.chain
            .specific
            .iter()
            .flat_map(|layer| layer.decls)
            .find(|(declared, _)| *declared == slot)
            .is_some_and(|(_, decl)| matches!(decl, Decl::Provide(_)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Codec, DecoderCodec};

    #[test]
    fn plan_preserves_resolution_and_provenance_for_every_platform() {
        for kind in [
            HardwareKind::Generic,
            HardwareKind::Jetson,
            HardwareKind::N100,
            HardwareKind::Rk3588,
        ] {
            for board in [None, Some(BoardId::OrangePi5Plus)] {
                let plan = PlatformPlan::with_board(kind, board);
                let chain = chain_for(kind, board);
                assert_eq!(plan.sealed(), chain.sealed);
                for slot in [
                    Slot::Decode(DecoderCodec::H264),
                    Slot::Decode(DecoderCodec::H265),
                    Slot::Decode(DecoderCodec::Mjpeg),
                    Slot::Normalize,
                    Slot::Compose,
                    Slot::Encode(Codec::H264),
                    Slot::Encode(Codec::H265),
                    Slot::PreviewEncode,
                    Slot::NetworkDecode,
                ] {
                    match resolve(chain, slot) {
                        Resolution::Selected { layer, provider } => {
                            assert_eq!(plan.provider(slot), Ok(provider), "{kind:?} {slot:?}");
                            assert_eq!(
                                plan.from_specific(slot),
                                chain.specific.iter().any(|specific| specific.id == layer),
                                "{kind:?} {slot:?}"
                            );
                        }
                        unsupported @ Resolution::Unsupported { .. } => {
                            assert_eq!(plan.provider(slot), Err(unsupported));
                            assert!(!plan.from_specific(slot));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn specific_refusal_stops_provenance_before_a_later_provider() {
        static FIRST: super::super::Layer = super::super::Layer {
            id: "refusing-chip",
            decls: &[(Slot::Normalize, Decl::Forbid("test refusal"))],
            quirks: &[],
            default_codec: None,
        };
        static CHAIN: Chain = Chain {
            board: None,
            specific: &[&FIRST, &super::super::layers::rockchip_mpp::LAYER],
            general: &[&super::super::layers::generic::LAYER],
            sealed: false,
        };
        let plan = PlatformPlan::from_chain(HardwareKind::Rk3588, &CHAIN);
        assert_eq!(
            plan.provider(Slot::Normalize),
            Err(Resolution::Unsupported {
                slot: Slot::Normalize,
                layer: "refusing-chip",
                reason: "test refusal",
            })
        );
        assert!(!plan.from_specific(Slot::Normalize));
        assert!(plan.quirk(Quirk::AllocationRouter));
        assert!(plan.quirk(Quirk::MppFormatTap));
        assert!(!plan.quirk(Quirk::SnpsHdmirx));
    }
}
