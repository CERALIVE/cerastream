//! Translation between persisted ALSA-card selections and live PipeWire nodes.
//!
//! CeraLive persists audio selections as `hw:CARD=<id>` and accepts equivalent
//! `plughw:` / bare-card spellings. PipeWire opens the same hardware through
//! `pipewiresrc target-object=<node.name|object.serial>`. This pure module bridges
//! those namespaces without changing config bytes or selecting a fallback mic.

use super::alsa_pcm::AlsaPcmSpec;

/// PipeWire properties that relate a live source node to an ALSA card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipeWireNodeIdentity {
    /// Session-manager-stable `pipewiresrc` target.
    pub node_name: Option<String>,
    /// Stable ALSA card id (`api.alsa.card.id` / `alsa.id`).
    pub alsa_card_id: Option<String>,
    /// ALSA card name, used when no dedicated id is published.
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

    /// The live value accepted by `pipewiresrc target-object=`.
    #[must_use]
    pub fn target_object(&self) -> Option<&str> {
        non_empty(self.node_name.as_deref()).or_else(|| non_empty(self.object_serial.as_deref()))
    }

    fn matches_card(&self, card_id: &str) -> bool {
        self.card_aliases().any(|candidate| candidate == card_id)
    }

    fn card_aliases(&self) -> impl Iterator<Item = &str> {
        [
            self.alsa_card_id.as_deref(),
            self.alsa_card_name.as_deref(),
            self.alsa_card_index.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|value| non_empty(Some(value)))
    }
}

/// Resolve a persisted card selection to its matching live PipeWire target.
#[must_use]
pub fn resolve_target<'a>(
    selection: &str,
    nodes: impl IntoIterator<Item = &'a PipeWireNodeIdentity>,
) -> Option<&'a str> {
    let selection = AlsaPcmSpec::classify(selection);
    let card_id = selection.card_id()?;
    nodes
        .into_iter()
        .find(|node| node.matches_card(card_id))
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
}
