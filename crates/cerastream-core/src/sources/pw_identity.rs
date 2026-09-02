//! Translation between persisted audio selections and live PipeWire nodes.
//!
//! CeraLive persists ALSA-backed selections as `hw:CARD=<id>` and accepts equivalent
//! `plughw:` / bare-card spellings. PipeWire opens the same hardware through
//! `pipewiresrc target-object=<node.name|object.serial>`. This pure module bridges
//! those namespaces without changing config bytes or selecting a fallback mic.
//!
//! A node need not be ALSA-backed at all. A Bluetooth microphone publishes a
//! `node.name` and an `object.serial` and no `api.alsa.*` properties whatsoever, so
//! it has no card alias to match — which is why a node's OWN address is an alias
//! here too, resolved by the SAME [`resolve_target`]. That is deliberately all the
//! engine knows about it: a card-less node is just another node, and no Bluetooth
//! vocabulary, MAC parsing, or BlueZ dependency enters the engine to address it.

use super::alsa_pcm::AlsaPcmSpec;

/// PipeWire properties that relate a live source node to an ALSA card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipeWireNodeIdentity {
    /// Session-manager-stable `pipewiresrc` target.
    pub node_name: Option<String>,
    /// Stable ALSA card id resolved from the Node's numeric card linkage.
    pub alsa_card_id: Option<String>,
    /// Descriptive ALSA card name retained as a compatibility alias.
    pub alsa_card_name: Option<String>,
    /// Runtime ALSA index used by legacy `hw:<N>` platform defaults.
    pub alsa_card_index: Option<String>,
    /// Live target fallback when `node.name` is absent.
    pub object_serial: Option<String>,
}

impl PipeWireNodeIdentity {
    /// Convert this node to the persisted `hw:CARD=<id>` vocabulary.
    #[must_use]
    pub fn persisted_device(&self) -> Option<String> {
        self.card_aliases()
            .next()
            .map(|card| format!("hw:CARD={card}"))
    }

    /// The address a card-less node is persisted and re-selected under.
    ///
    /// `node.name` only: `object.serial` is re-issued per node creation, so
    /// persisting it names a different node after the next reconnect.
    #[must_use]
    pub fn node_address(&self) -> Option<&str> {
        non_empty(self.node_name.as_deref())
    }

    /// The live value accepted by `pipewiresrc target-object=`.
    #[must_use]
    pub fn target_object(&self) -> Option<&str> {
        non_empty(self.node_name.as_deref()).or_else(|| non_empty(self.object_serial.as_deref()))
    }

    fn matches_card_id(&self, card_id: &str) -> bool {
        non_empty(self.alsa_card_id.as_deref()) == Some(card_id)
    }

    fn matches_legacy_card_alias(&self, card_id: &str) -> bool {
        self.legacy_card_aliases()
            .any(|candidate| candidate == card_id)
    }

    fn matches_node_address(&self, selection: &str) -> bool {
        [self.node_name.as_deref(), self.object_serial.as_deref()]
            .into_iter()
            .filter_map(|value| non_empty(value))
            .any(|candidate| candidate == selection)
    }

    pub(super) fn card_aliases(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.alsa_card_id.as_deref())
            .chain(self.legacy_card_aliases().map(Some))
            .flatten()
            .filter_map(|value| non_empty(Some(value)))
    }

    fn legacy_card_aliases(&self) -> impl Iterator<Item = &str> {
        [
            self.alsa_card_name.as_deref(),
            self.alsa_card_index.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|value| non_empty(Some(value)))
    }
}

/// Resolve a persisted selection to its matching live PipeWire target.
///
/// True ALSA card ids are matched FIRST across every node. Descriptive card names
/// and numeric indices form a compatibility pass only after no id matched; this
/// prevents a USB card's id from being intercepted by another card with that name.
/// A node's own address is the final pass, and the only one a card-less node
/// (Bluetooth, network, virtual) can satisfy.
#[must_use]
pub fn resolve_target<'a>(
    selection: &str,
    nodes: impl IntoIterator<Item = &'a PipeWireNodeIdentity>,
) -> Option<&'a str> {
    let address = selection.trim();
    if address.is_empty() {
        return None;
    }
    let card_id = AlsaPcmSpec::classify(selection)
        .card_id()
        .map(str::to_string);
    let nodes: Vec<&PipeWireNodeIdentity> = nodes.into_iter().collect();
    card_id
        .and_then(|card_id| {
            nodes
                .iter()
                .find(|node| node.matches_card_id(&card_id))
                .or_else(|| {
                    nodes
                        .iter()
                        .find(|node| node.matches_legacy_card_alias(&card_id))
                })
                .copied()
        })
        .or_else(|| {
            nodes
                .iter()
                .find(|node| node.matches_node_address(address))
                .copied()
        })
        .and_then(PipeWireNodeIdentity::target_object)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD_ID: &str = "DJIPocket3";
    const NODE_NAME: &str = "alsa_input.usb-DJI_Pocket3.analog-stereo";

    fn node() -> PipeWireNodeIdentity {
        PipeWireNodeIdentity {
            node_name: Some(NODE_NAME.to_string()),
            alsa_card_id: Some(CARD_ID.to_string()),
            alsa_card_name: Some("DJI Pocket 3".to_string()),
            alsa_card_index: Some("5".to_string()),
            object_serial: Some("71".to_string()),
        }
    }

    #[test]
    fn hw_card_selection_resolves_to_the_pipewire_node() {
        let node = node();

        assert_eq!(
            resolve_target("hw:CARD=DJIPocket3", [&node]),
            Some(NODE_NAME)
        );
    }

    #[test]
    fn plughw_selection_resolves_to_the_same_pipewire_node() {
        let node = node();

        assert_eq!(
            resolve_target("plughw:CARD=DJIPocket3,DEV=0", [&node]),
            Some(NODE_NAME)
        );
    }

    #[test]
    fn bare_card_id_resolves_to_the_same_pipewire_node() {
        let node = node();

        assert_eq!(resolve_target(CARD_ID, [&node]), Some(NODE_NAME));
    }

    #[test]
    fn usb_card_id_outranks_another_cards_matching_name() {
        let name_collision = PipeWireNodeIdentity {
            node_name: Some("alsa_input.usb-Other_Camera.analog-stereo".to_string()),
            alsa_card_id: Some("OtherCamera".to_string()),
            alsa_card_name: Some(CARD_ID.to_string()),
            alsa_card_index: Some("6".to_string()),
            object_serial: Some("72".to_string()),
        };
        let usb = node();

        assert_eq!(
            resolve_target("hw:CARD=DJIPocket3", [&name_collision, &usb]),
            Some(NODE_NAME),
            "the parent card id wins over a descriptive-name collision"
        );
    }

    #[test]
    fn unknown_card_is_unmappable_instead_of_selecting_another_node() {
        let node = node();

        assert_eq!(resolve_target("hw:CARD=unknown", [&node]), None);
    }

    #[test]
    fn node_properties_round_trip_through_the_persisted_vocabulary() {
        let node = node();
        let persisted = node.persisted_device().expect("stable card vocabulary");

        assert_eq!(persisted, "hw:CARD=DJIPocket3");
        assert_eq!(resolve_target(&persisted, [&node]), Some(NODE_NAME));
    }

    #[test]
    fn numeric_platform_default_matches_the_pipewire_card_index() {
        let node = node();

        assert_eq!(resolve_target("hw:5", [&node]), Some(NODE_NAME));
    }

    #[test]
    fn object_serial_is_the_target_fallback_when_node_name_is_absent() {
        let node = PipeWireNodeIdentity {
            node_name: None,
            ..node()
        };

        assert_eq!(resolve_target("hw:CARD=DJIPocket3", [&node]), Some("71"));
    }

    const BT_NODE_NAME: &str = "bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit";

    /// A Bluetooth microphone's node carries no `api.alsa.*` property at all.
    fn card_less_node() -> PipeWireNodeIdentity {
        PipeWireNodeIdentity {
            node_name: Some(BT_NODE_NAME.to_string()),
            object_serial: Some("104".to_string()),
            ..PipeWireNodeIdentity::default()
        }
    }

    #[test]
    fn a_card_less_node_resolves_through_its_own_address() {
        let nodes = [node(), card_less_node()];

        assert_eq!(
            resolve_target(BT_NODE_NAME, nodes.iter()),
            Some(BT_NODE_NAME)
        );
    }

    #[test]
    fn a_card_less_node_is_addressable_by_its_live_serial() {
        let node = card_less_node();

        assert_eq!(resolve_target("104", [&node]), Some(BT_NODE_NAME));
    }

    #[test]
    fn a_card_less_node_persists_under_its_node_name_not_its_serial() {
        let node = card_less_node();

        assert_eq!(node.persisted_device(), None);
        assert_eq!(node.node_address(), Some(BT_NODE_NAME));
        assert_eq!(
            resolve_target(node.node_address().expect("node address"), [&node]),
            Some(BT_NODE_NAME)
        );
    }

    #[test]
    fn a_card_selection_never_falls_through_to_a_card_less_node() {
        let nodes = [card_less_node()];

        assert_eq!(resolve_target("hw:CARD=DJIPocket3", nodes.iter()), None);
    }

    /// Card aliases win across the WHOLE list, so registry order cannot make a
    /// card-less node intercept the card that actually owns the selection.
    #[test]
    fn a_card_alias_outranks_a_node_address_spelling_the_same_string() {
        let decoy = PipeWireNodeIdentity {
            node_name: Some(CARD_ID.to_string()),
            object_serial: Some("9".to_string()),
            ..PipeWireNodeIdentity::default()
        };
        let nodes = [decoy, node()];

        assert_eq!(resolve_target(CARD_ID, nodes.iter()), Some(NODE_NAME));
    }

    #[test]
    fn an_empty_selection_resolves_to_nothing() {
        let nodes = [node(), card_less_node()];

        assert_eq!(resolve_target("   ", nodes.iter()), None);
    }
}
