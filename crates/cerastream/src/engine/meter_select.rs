//! The idle meter's ALSA candidate policy (ADR-0007 §10-§11): which cards are
//! eligible, and in what order the coordinator walks them.
//!
//! Split out of [`super::audio_meter`] so that module holds only the coordinator's
//! own lease/lifecycle behaviour. The delivery-confirmation demotion that judges
//! these candidates stays there — this module answers "which cards, in what order",
//! never "which one works".

use cerastream_core::config::AudioBackend;
use cerastream_core::sources::{
    resolve_identities, resolve_pipewire_target, AlsaPcmSpec, DeviceKind, DeviceRegistry,
    DiscoveredDevice,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MeterTargetKind {
    Card { card_id: String },
    Opaque,
}

/// The idle ALSA device the meter should sample, plus its stable identity.
pub(super) struct MeterTarget {
    pub(super) device: String,
    pub(super) capture_target: String,
    pub(super) identity: Option<String>,
    pub(super) kind: MeterTargetKind,
}

impl MeterTarget {
    pub(super) fn opaque(device: String) -> Self {
        Self {
            capture_target: device.clone(),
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
pub(super) fn select_idle_candidates(
    registry: &DeviceRegistry,
    backend: AudioBackend,
) -> Vec<MeterTarget> {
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
            let selection = format!("hw:CARD={card}");
            let capture_target = match backend {
                AudioBackend::Alsa => selection.clone(),
                AudioBackend::Pipewire => {
                    resolve_pipewire_target(&selection, [device.pipewire_node.as_ref()?])?
                        .to_string()
                }
            };
            Some(MeterTarget {
                device: selection,
                capture_target,
                identity: identity.stable_id.clone(),
                kind: MeterTargetKind::Card {
                    card_id: card.to_string(),
                },
            })
        })
        .collect()
}
