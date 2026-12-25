//! Reading a `GstDevice`'s property structure across provider namespaces.
//!
//! Every device provider describes the same hardware under its OWN property
//! names, and the namespaces do not overlap. GStreamer's v4l2 provider publishes
//! `v4l2.device.*` (gst-plugins-good `sys/v4l2/gstv4l2deviceprovider.c`) while
//! PipeWire publishes `api.v4l2.cap.*`; gudev keys the node on `device.path`
//! while PipeWire keys it on `api.v4l2.path`. Each lookup here therefore takes a
//! CANDIDATE LIST, most-authoritative first, so one call spans every provider
//! that can surface a device.
//!
//! Asking for a single provider's key is the bug class this module exists to
//! prevent: reading only PipeWire's `api.v4l2.cap.driver` left every video
//! device's `driver` and `bus` hint permanently `None` on the device image (which
//! ships no PipeWire at all), which demoted the SoC HDMI-RX to the raw-caps
//! `Camlink` fallback and reported every device as `transport: onboard`.

use gstreamer as gst;

use super::device::{DeviceKind, PlatformHints};
use super::pw_identity::PipeWireNodeIdentity;

const VIDEO_DRIVER_KEYS: &[&str] = &["v4l2.device.driver", "api.v4l2.cap.driver"];
const VIDEO_BUS_KEYS: &[&str] = &["v4l2.device.bus_info", "api.v4l2.cap.bus_info"];

/// One candidate each: the `alsa.*` names are provider-neutral — GStreamer's
/// `alsadeviceprovider` and PipeWire's ALSA card profile publish both.
const AUDIO_DRIVER_KEYS: &[&str] = &["alsa.driver_name"];
const AUDIO_BUS_KEYS: &[&str] = &["alsa.long_card_name"];

const PATH_KEYS: &[&str] = &["device.path", "api.v4l2.path", "api.alsa.path"];
const SERIAL_KEYS: &[&str] = &["device.serial", "serial", "api.v4l2.cap.bus_info"];
/// The address a provider advertises for the node's own device. One candidate
/// today — PipeWire's BlueZ device profile publishes `api.bluez5.address` — but
/// it is a key like every other key in this file, read without interpretation.
const DEVICE_ADDRESS_KEYS: &[&str] = &["api.bluez5.address"];
const AUDIO_CARD_KEYS: &[&str] = &["alsa.id", "alsa.card_name", "api.alsa.card.name"];

const PIPEWIRE_CARD_NAME_KEYS: &[&str] = &["alsa.card_name", "api.alsa.card.name"];
const PIPEWIRE_CARD_INDEX_KEYS: &[&str] = &["api.alsa.pcm.card", "alsa.card"];

/// The cross-provider-stable device path — the registry's de-duplication key.
pub(super) fn device_path(props: Option<&gst::Structure>) -> Option<String> {
    first_str(props, PATH_KEYS)
}

pub(super) fn device_serial(props: Option<&gst::Structure>) -> Option<String> {
    first_str(props, SERIAL_KEYS)
}

/// The device address the node advertises, when its provider publishes one.
///
/// Opaque, exactly like [`device_serial`]: the engine neither parses this value
/// nor learns anything about the device from its presence. A consumer that owns
/// the address space is the one that matches on it.
pub(super) fn device_address(props: Option<&gst::Structure>) -> Option<String> {
    first_str(props, DEVICE_ADDRESS_KEYS)
}

/// Candidate ALSA card identifiers for exclusion matching.
pub(super) fn audio_card_ids(
    props: Option<&gst::Structure>,
    pipewire_node: Option<&PipeWireNodeIdentity>,
) -> Vec<String> {
    if let Some(node) = pipewire_node {
        return node.card_aliases().map(str::to_string).collect();
    }
    AUDIO_CARD_KEYS
        .iter()
        .filter_map(|key| str_prop(props, key))
        .collect()
}

pub(super) fn is_pipewire_provider(props: Option<&gst::Structure>) -> bool {
    props.is_some_and(|props| props.name().as_str() == "pipewire-proplist")
}

pub(super) fn pipewire_node_identity(
    props: Option<&gst::Structure>,
) -> Option<PipeWireNodeIdentity> {
    pipewire_node_identity_with(props, super::alsa_hotplug::alsa_card_id_from_index)
}

pub(super) fn pipewire_node_identity_with(
    props: Option<&gst::Structure>,
    card_id_from_index: impl FnOnce(&str) -> Option<String>,
) -> Option<PipeWireNodeIdentity> {
    let props = props.filter(|_| is_pipewire_provider(props))?;
    let alsa_card_index = first_str(Some(props), PIPEWIRE_CARD_INDEX_KEYS);
    // GstPipeWireDevice exposes the Node proplist only. Node `alsa.id` is the
    // PCM id, while `alsa.card` is the numeric link to the same ALSA card as the
    // parent PipeWire Device. Resolve that index through ALSA's authoritative
    // card table instead of treating descriptive names as card ids.
    let alsa_card_id = alsa_card_index.as_deref().and_then(card_id_from_index);
    let identity = PipeWireNodeIdentity {
        node_name: str_prop(Some(props), "node.name"),
        alsa_card_id,
        alsa_card_name: first_str(Some(props), PIPEWIRE_CARD_NAME_KEYS),
        alsa_card_index,
        object_serial: str_prop(Some(props), "object.serial"),
    };
    if identity.target_object().is_some() {
        Some(identity)
    } else {
        None
    }
}

pub(super) fn platform_hints(
    props: Option<&gst::Structure>,
    kind: DeviceKind,
    object_path: Option<String>,
) -> PlatformHints {
    let (driver_keys, bus_keys) = match kind {
        DeviceKind::Video => (VIDEO_DRIVER_KEYS, VIDEO_BUS_KEYS),
        DeviceKind::Audio => (AUDIO_DRIVER_KEYS, AUDIO_BUS_KEYS),
    };
    PlatformHints {
        api: str_prop(props, "device.api"),
        driver: first_str(props, driver_keys),
        bus: first_str(props, bus_keys),
        vendor_id: str_prop(props, "device.vendor.id"),
        product_id: str_prop(props, "device.product.id"),
        object_path,
    }
}

pub(super) fn str_prop(props: Option<&gst::Structure>, key: &str) -> Option<String> {
    props.and_then(|s| s.get::<String>(key).ok())
}

/// The first of `keys` the device actually publishes.
fn first_str(props: Option<&gst::Structure>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| str_prop(props, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_node_resolves_usb_card_id_from_numeric_card_link() {
        gst::init().expect("gst init");
        let props = gst::Structure::builder("pipewire-proplist")
            .field("node.name", "alsa_input.usb-DJI_Pocket3.analog-stereo")
            .field("device.id", "58")
            .field("alsa.id", "DJI Pocket 3 USB Audio PCM")
            .field("alsa.card", "5")
            .field("alsa.card_name", "DJI Pocket 3")
            .build();

        let identity = pipewire_node_identity_with(Some(&props), |index| {
            (index == "5").then(|| "Pocket3".to_string())
        })
        .expect("the PipeWire node has a target");

        assert_eq!(identity.alsa_card_id.as_deref(), Some("Pocket3"));
        assert_eq!(identity.alsa_card_name.as_deref(), Some("DJI Pocket 3"));
        assert_ne!(
            identity.alsa_card_id.as_deref(),
            Some("DJI Pocket 3 USB Audio PCM")
        );
    }
}
