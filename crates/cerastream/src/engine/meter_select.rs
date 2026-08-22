//! The idle meter's ALSA candidate policy (ADR-0007 §10-§11): which cards are
//! eligible, and in what order the coordinator walks them.
//!
//! Split out of [`super::audio_meter`] so that module holds only the coordinator's
//! own lease/lifecycle behaviour. The delivery-confirmation demotion that judges
//! these candidates stays there — this module answers "which cards, in what order",
//! never "which one works".

use cerastream_core::sources::{
    resolve_identities, AlsaPcmSpec, DeviceKind, DeviceRegistry, DiscoveredDevice,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MeterTargetKind {
    Card { card_id: String },
    Opaque,
}

/// The idle ALSA device the meter should sample, plus its stable identity.
pub(super) struct MeterTarget {
    pub(super) device: String,
    pub(super) identity: Option<String>,
    pub(super) kind: MeterTargetKind,
}

impl MeterTarget {
    pub(super) fn opaque(device: String) -> Self {
        Self {
            device,
            identity: None,
            kind: MeterTargetKind::Opaque,
        }
    }

    pub(super) fn same_endpoint(&self, device: &str) -> bool {
        AlsaPcmSpec::classify(&self.device).same_endpoint(&AlsaPcmSpec::classify(device))
    }
}

/// The idle meter's ALSA candidates in enumeration order: every audio device
/// carrying an `alsa_card_id`, resolved to `hw:CARD=<id>` with its stable identity.
///
/// Enumeration order is a preference, not a verdict. It says nothing about whether a
/// card can actually deliver samples — a powered-off wireless receiver enumerates and
/// opens exactly like a live mic — so [`super::audio_meter::AudioMeter::reconcile`] walks this list and
/// demotes any candidate that owns the handle without producing audio.
pub(super) fn select_idle_candidates(registry: &DeviceRegistry) -> Vec<MeterTarget> {
    let devices: Vec<DiscoveredDevice> = registry.list().into_iter().cloned().collect();
    let identities = resolve_identities(&devices);
    devices
        .iter()
        .zip(identities.iter())
        .filter_map(|(device, identity)| {
            if device.kind != DeviceKind::Audio {
                return None;
            }
            let card = device.alsa_card_id.as_deref()?;
            Some(MeterTarget {
                device: format!("hw:CARD={card}"),
                identity: identity.stable_id.clone(),
                kind: MeterTargetKind::Card {
                    card_id: card.to_string(),
                },
            })
        })
        .collect()
}

/// The ALSA card identity inside a capture-device string, so `hw:CARD=usbaudio`,
/// `plughw:CARD=usbaudio,DEV=0` and a bare `usbaudio` all resolve to one card. The
/// preference arrives from CeraUI's selector and is compared against the registry's
/// own `hw:CARD=<id>` form, which only agree once both are reduced to the card id.
pub(super) fn alsa_card_key(device: &str) -> Result<String, String> {
    AlsaPcmSpec::classify(device)
        .card_id()
        .map(str::to_string)
        .ok_or_else(|| format!("ALSA PCM {device:?} has no physical card identity"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_key_rejects_an_opaque_pcm_by_name() {
        let pcm = "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco";
        let error = alsa_card_key(pcm).expect_err("plugin PCMs have no card key");

        assert!(error.contains(pcm));
        assert!(error.contains("no physical card identity"));
    }
}
