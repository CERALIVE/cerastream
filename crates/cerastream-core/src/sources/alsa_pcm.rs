//! Classification for ALSA PCM strings accepted from operator configuration.
//!
//! Physical cards have an identity the device registry can reconcile. Plugin
//! PCMs such as BlueALSA are opaque ALSA addresses: their presence and lifecycle
//! belong to the plugin, not `/proc/asound` or `GstDeviceMonitor`.

/// An ALSA PCM address, split by whether it has a physical card identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlsaPcmSpec {
    /// A physical ALSA card address. `device` is retained verbatim for `alsasrc`;
    /// `card_id` is the stable key used for registry and lease comparisons.
    Card { device: String, card_id: String },
    /// A plugin-defined PCM address that must be passed to ALSA verbatim.
    Opaque(String),
}

impl AlsaPcmSpec {
    /// Classify an ALSA PCM address without opening it.
    #[must_use]
    pub fn classify(device: &str) -> Self {
        let device = device.trim().to_string();
        match card_id(&device) {
            Some(card_id) => Self::Card { device, card_id },
            None => Self::Opaque(device),
        }
    }

    /// The exact address to pass to `alsasrc device=`.
    #[must_use]
    pub fn device(&self) -> &str {
        match self {
            Self::Card { device, .. } | Self::Opaque(device) => device,
        }
    }

    /// Stable physical-card identity, absent for plugin-defined PCMs.
    #[must_use]
    pub fn card_id(&self) -> Option<&str> {
        match self {
            Self::Card { card_id, .. } => Some(card_id),
            Self::Opaque(_) => None,
        }
    }

    /// Whether two spellings address the same lease/hotplug identity.
    #[must_use]
    pub fn same_endpoint(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Card { card_id: left, .. }, Self::Card { card_id: right, .. }) => left == right,
            (Self::Opaque(left), Self::Opaque(right)) => left == right,
            _ => false,
        }
    }
}

fn card_id(device: &str) -> Option<String> {
    let head = device.split(',').next()?;
    if !head.contains(':') {
        return (!head.is_empty()).then(|| head.to_string());
    }
    let (plugin, address) = head.split_once(':')?;
    if !matches!(plugin, "hw" | "plughw") {
        return None;
    }
    let card = address.strip_prefix("CARD=").unwrap_or(address);
    (!card.is_empty() && !card.contains('=')).then(|| card.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_card_spellings_share_one_identity() {
        for device in ["usbaudio", "hw:CARD=usbaudio", "plughw:CARD=usbaudio,DEV=0"] {
            assert_eq!(
                AlsaPcmSpec::classify(device).card_id(),
                Some("usbaudio"),
                "{device}"
            );
        }
        assert_eq!(AlsaPcmSpec::classify("hw:5").card_id(), Some("5"));
    }

    #[test]
    fn plugin_pcm_is_opaque_and_preserved_verbatim() {
        let raw = "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco";
        let spec = AlsaPcmSpec::classify(raw);
        assert_eq!(spec, AlsaPcmSpec::Opaque(raw.to_string()));
        assert_eq!(spec.device(), raw);
        assert_eq!(spec.card_id(), None);
    }

    #[test]
    fn opaque_identity_is_exact_not_card_aliased() {
        let left = AlsaPcmSpec::classify("bluealsa:DEV=AA,PROFILE=sco");
        let same = AlsaPcmSpec::classify("bluealsa:DEV=AA,PROFILE=sco");
        let other = AlsaPcmSpec::classify("bluealsa:DEV=AA,PROFILE=a2dp");
        assert!(left.same_endpoint(&same));
        assert!(!left.same_endpoint(&other));
    }
}
