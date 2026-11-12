use super::{Chain, Decl, Provider, Slot};

/// The selected provider's provenance or the layer that refused the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Selected {
        layer: &'static str,
        provider: &'static Provider,
    },
    Unsupported {
        slot: Slot,
        layer: &'static str,
        reason: &'static str,
    },
}

/// Resolve a slot without probing hardware or consulting the board's quirks.
#[must_use]
pub fn resolve(chain: &Chain, slot: Slot) -> Resolution {
    let general = if chain.sealed { &[][..] } else { chain.general };
    let mut last_layer = "none";
    for layer in chain.specific.iter().chain(general) {
        last_layer = layer.id;
        if let Some((_, decl)) = layer.decls.iter().find(|(declared, _)| *declared == slot) {
            return match decl {
                Decl::Provide(provider) => Resolution::Selected {
                    layer: layer.id,
                    provider,
                },
                Decl::Forbid(reason) => Resolution::Unsupported {
                    slot,
                    layer: layer.id,
                    reason,
                },
            };
        }
    }
    Resolution::Unsupported {
        slot,
        layer: last_layer,
        reason: if chain.sealed {
            "sealed: no specific provider"
        } else {
            "no layer declares"
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{BoardLayer, Decl, Layer, Quirk};
    use crate::{Codec, DecoderCodec};

    const SLOTS: [Slot; 9] = [
        Slot::Decode(DecoderCodec::H264),
        Slot::Decode(DecoderCodec::H265),
        Slot::Decode(DecoderCodec::Mjpeg),
        Slot::Normalize,
        Slot::Compose,
        Slot::Encode(Codec::H264),
        Slot::Encode(Codec::H265),
        Slot::PreviewEncode,
        Slot::NetworkDecode,
    ];
    static GENERAL: Layer = Layer {
        id: "general",
        decls: &[
            (Slot::Normalize, Decl::Provide(Provider::Autoplug)),
            (Slot::NetworkDecode, Decl::Provide(Provider::Autoplug)),
        ],
        quirks: &[],
        default_codec: None,
    };
    static SPECIFIC: Layer = Layer {
        id: "specific",
        decls: &[
            (Slot::Compose, Decl::Provide(Provider::Autoplug)),
            (Slot::Normalize, Decl::Forbid("no converter")),
        ],
        quirks: &[],
        default_codec: None,
    };
    static EMPTY: Layer = Layer {
        id: "empty",
        decls: &[],
        quirks: &[],
        default_codec: None,
    };
    static CHAIN: Chain = Chain {
        board: None,
        specific: &[&SPECIFIC, &EMPTY],
        general: &[&GENERAL],
        sealed: false,
    };

    #[test]
    fn sealed_chain_refuses_a_provider_declared_only_in_general_layers() {
        let chain = Chain {
            sealed: true,
            ..CHAIN
        };
        assert_eq!(
            resolve(&chain, Slot::NetworkDecode),
            Resolution::Unsupported {
                slot: Slot::NetworkDecode,
                layer: "empty",
                reason: "sealed: no specific provider",
            }
        );
    }

    #[test]
    fn unsealed_chain_selects_a_general_provider_after_absent_specific_slots() {
        assert_eq!(
            resolve(&CHAIN, Slot::NetworkDecode),
            Resolution::Selected {
                layer: "general",
                provider: &Provider::Autoplug
            }
        );
    }

    #[test]
    fn specific_forbid_stops_before_a_general_provide() {
        assert_eq!(
            resolve(&CHAIN, Slot::Normalize),
            Resolution::Unsupported {
                slot: Slot::Normalize,
                layer: "specific",
                reason: "no converter",
            }
        );
    }

    #[test]
    fn first_specific_layer_overrides_one_slot_and_inherits_all_other_slots() {
        static FIRST: Layer = Layer {
            id: "first",
            decls: &[(Slot::Compose, Decl::Forbid("test override"))],
            quirks: &[],
            default_codec: None,
        };
        static OVERRIDE: Chain = Chain {
            specific: &[&FIRST, &SPECIFIC, &EMPTY],
            ..CHAIN
        };
        for slot in SLOTS {
            let expected = if slot == Slot::Compose {
                Resolution::Unsupported {
                    slot,
                    layer: "first",
                    reason: "test override",
                }
            } else {
                resolve(&CHAIN, slot)
            };
            assert_eq!(resolve(&OVERRIDE, slot), expected, "{slot:?}");
        }
    }

    #[test]
    fn board_quirks_do_not_change_any_slot_resolution() {
        static BOARD: BoardLayer = BoardLayer {
            id: "test-board",
            quirks: &[Quirk::SnpsHdmirx],
        };
        let chain = Chain {
            board: Some(&BOARD),
            ..CHAIN
        };
        for slot in SLOTS {
            assert_eq!(resolve(&chain, slot), resolve(&CHAIN, slot), "{slot:?}");
        }
    }

    #[test]
    fn undeclared_slot_names_the_last_layer_examined() {
        assert_eq!(
            resolve(&CHAIN, Slot::PreviewEncode),
            Resolution::Unsupported {
                slot: Slot::PreviewEncode,
                layer: "general",
                reason: "no layer declares",
            }
        );
    }

    #[test]
    fn general_forbid_stops_before_later_general_providers() {
        static FORBIDDEN: Chain = Chain {
            specific: &[],
            general: &[&SPECIFIC, &GENERAL],
            ..CHAIN
        };
        assert_eq!(
            resolve(&FORBIDDEN, Slot::Normalize),
            Resolution::Unsupported {
                slot: Slot::Normalize,
                layer: "specific",
                reason: "no converter",
            }
        );
    }
}
