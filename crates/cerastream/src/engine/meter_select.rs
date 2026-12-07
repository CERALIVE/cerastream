//! The idle meter's ALSA candidate policy (ADR-0007 §10-§11): which cards are
//! eligible, and in what order the coordinator walks them.
//!
//! Split out of [`super::audio_meter`] so that module holds only the coordinator's
//! own lease/lifecycle behaviour. The delivery-confirmation demotion that judges
//! these candidates stays there — this module answers "which cards, in what order",
//! never "which one works".

use cerastream_core::config::AudioBackend;
use cerastream_core::sources::{
    resolve_pipewire_target, stable_identity, AlsaPcmSpec, DeviceKind, DeviceRegistry,
    DiscoveredDevice,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MeterTargetKind {
    Card { card_id: String },
    Opaque,
}

/// The idle ALSA device the meter should sample, plus its stable identity.
#[derive(Clone)]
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

/// [`idle_candidates`] over the registry's current devices.
#[cfg(test)]
pub(super) fn select_idle_candidates(
    registry: &DeviceRegistry,
    backend: AudioBackend,
) -> Vec<MeterTarget> {
    idle_candidates(&idle_devices(registry), backend)
}

/// The registry's audio devices, copied so selection can run after its lock is released.
pub(super) fn idle_devices(registry: &DeviceRegistry) -> Vec<DiscoveredDevice> {
    let audio = registry.list().into_iter();
    audio
        .filter(|device| device.kind == DeviceKind::Audio)
        .cloned()
        .collect()
}

/// The idle meter's ALSA candidates in enumeration order: every audio device
/// carrying an `alsa_card_id`, resolved to `hw:CARD=<id>` with its stable identity.
///
/// Enumeration order is a preference, not a verdict. It says nothing about whether a
/// card can actually deliver samples — a powered-off wireless receiver enumerates and
/// opens exactly like a live mic — so [`super::audio_meter::AudioMeter::reconcile`] walks this list and
/// demotes any candidate that owns the handle without producing audio.
pub(super) fn idle_candidates(
    devices: &[DiscoveredDevice],
    backend: AudioBackend,
) -> Vec<MeterTarget> {
    devices
        .iter()
        .filter(|device| device.kind == DeviceKind::Audio)
        .filter_map(|device| {
            let (selection, capture_target) = idle_selection(device, backend)?;
            Some(MeterTarget {
                kind: target_kind(&selection),
                device: selection,
                capture_target,
                identity: stable_identity(device),
            })
        })
        .collect()
}

/// A candidate's identity is classified from its own selection string, exactly as
/// `preferred_first` classifies the operator's preference — the two must agree or a
/// preference can never match the candidate it names.
fn target_kind(selection: &str) -> MeterTargetKind {
    match AlsaPcmSpec::classify(selection) {
        AlsaPcmSpec::Card { card_id, .. } => MeterTargetKind::Card { card_id },
        AlsaPcmSpec::Opaque(_) => MeterTargetKind::Opaque,
    }
}

/// The persisted selection and the live capture target for one idle candidate.
///
/// ALSA reaches a physical card and nothing else. PipeWire additionally meters a
/// card-less node — a Bluetooth microphone is one — under its own address, because
/// the sidecar opens `target-object` and never a `/proc/asound` card.
fn idle_selection(device: &DiscoveredDevice, backend: AudioBackend) -> Option<(String, String)> {
    let card = device
        .alsa_card_id
        .as_deref()
        .map(|card| format!("hw:CARD={card}"));
    match backend {
        AudioBackend::Alsa => card.map(|selection| (selection.clone(), selection)),
        AudioBackend::Pipewire => {
            let node = device.pipewire_node.as_ref()?;
            let selection = card.or_else(|| node.node_address().map(str::to_string))?;
            let target = resolve_pipewire_target(&selection, [node])?.to_string();
            Some((selection, target))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use cerastream_core::sources::{NullSink, PipeWireNodeIdentity};

    use super::*;

    const BT_NODE: &str = "bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit";

    fn registry_with_a_card_and_a_card_less_node() -> DeviceRegistry {
        let now = Instant::now();
        let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
        registry.observe_added(
            DiscoveredDevice::audio("USB microphone", "hw:CARD=usbaudio")
                .with_alsa_card_id("usbaudio")
                .with_pipewire_node(PipeWireNodeIdentity {
                    node_name: Some("alsa_input.usb-mic".to_string()),
                    alsa_card_id: Some("usbaudio".to_string()),
                    ..PipeWireNodeIdentity::default()
                }),
            now,
        );
        registry.observe_added(
            DiscoveredDevice::audio("Studio Headset", BT_NODE).with_pipewire_node(
                PipeWireNodeIdentity {
                    node_name: Some(BT_NODE.to_string()),
                    object_serial: Some("104".to_string()),
                    ..PipeWireNodeIdentity::default()
                },
            ),
            now,
        );
        registry.flush(now);
        registry
    }

    /// The tick's registry snapshot includes audio devices, not video devices.
    #[test]
    fn the_tick_copies_only_the_registrys_audio_devices() {
        let mut registry = registry_with_a_card_and_a_card_less_node();
        let now = Instant::now();
        registry.observe_added(DiscoveredDevice::video("USB camera", "/dev/video0"), now);
        registry.flush(now);
        assert_eq!(registry.list().len(), 3, "the camera is registered");

        let copied = idle_devices(&registry);

        assert!(
            copied.iter().all(|device| device.kind == DeviceKind::Audio),
            "the tick copies only the registry's audio devices: {copied:?}"
        );
        assert_eq!(copied.len(), 2);
    }

    #[test]
    fn pipewire_meters_a_card_less_node_under_its_own_address() {
        let registry = registry_with_a_card_and_a_card_less_node();

        let candidates = select_idle_candidates(&registry, AudioBackend::Pipewire);

        let addressed: Vec<(&str, &str)> = candidates
            .iter()
            .map(|candidate| (candidate.device.as_str(), candidate.capture_target.as_str()))
            .collect();
        assert_eq!(
            addressed,
            vec![
                (BT_NODE, BT_NODE),
                ("hw:CARD=usbaudio", "alsa_input.usb-mic"),
            ],
            "both nodes are candidates; each opens through its own resolved target"
        );
    }

    /// The ALSA arm opens `/proc/asound` cards and nothing else, so a node with no
    /// card is not a candidate there — this is the rollback hatch staying narrow.
    #[test]
    fn alsa_never_meters_a_node_with_no_card() {
        let registry = registry_with_a_card_and_a_card_less_node();

        let candidates = select_idle_candidates(&registry, AudioBackend::Alsa);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].device, "hw:CARD=usbaudio");
        assert_eq!(candidates[0].capture_target, "hw:CARD=usbaudio");
    }

    #[test]
    fn a_candidate_identity_matches_how_a_preference_is_classified() {
        let registry = registry_with_a_card_and_a_card_less_node();

        let candidates = select_idle_candidates(&registry, AudioBackend::Pipewire);

        assert_eq!(
            candidates[0].kind,
            MeterTargetKind::Card {
                card_id: BT_NODE.to_string()
            }
        );
        assert_eq!(
            candidates[1].kind,
            MeterTargetKind::Card {
                card_id: "usbaudio".to_string()
            },
            "a card candidate keeps the bare card id a preference classifies to"
        );
        assert!(candidates[0].same_endpoint(BT_NODE));
        assert!(!candidates[0].same_endpoint("hw:CARD=usbaudio"));
    }
}
