//! The resolution a capture Start encodes when it carries none: what CeraUI's
//! encoder dialog shows for the source (`seededAxisSelection` in CeraUI's
//! `ValidationAdapter.ts`), so the dialog and the stream agree.
//!
//! The dialog seeds 1080p and keeps it when the source offers it, else takes the
//! nearest offered size below, else above, else keeps 1080p. The offer is the
//! platform's size ladder (only the advertised default for a source that takes no
//! size override), narrowed by the device's modes in the format it is captured
//! in: a single mode (an HDMI receiver's current signal) caps the ladder, several
//! modes are an exact menu, and no modes narrow nothing.
//!
//! An ENCODE size only: the capture leg is not told to use it, so a camera
//! negotiates exactly as it does with no size. Nothing here opens a device: the
//! modes are what `list-devices` reports for a device it may not open, with an
//! HDMI receiver's last discovered signal (none means unknown, never the
//! driver's 32768x32768 range bound).

use cerastream_core::graph::{config_mapping, Framerate, Resolution};
use cerastream_core::sources::{DeliverableModes, DiscoveredDevice, DvProbe};
use cerastream_hal::{HardwareKind, VideoSourceDescriptor};
use cerastream_ipc::messages::CaptureDeviceKind;

use super::super::devices::{
    caps_for, capture_family_from_caps, current_modes, family_from_wire_kind, family_media_type,
};
use super::source_mode::rate_value;

/// CeraUI's `DEFAULT_ENCODE_RESOLUTION`.
const SEED: Resolution = Resolution::P1080;
const LADDER: [Resolution; 5] = [
    Resolution::P480,
    Resolution::P720,
    Resolution::P1080,
    Resolution::P1440,
    Resolution::P2160,
];

pub(crate) fn capture_default_resolution(
    platform: HardwareKind,
    source: Option<&VideoSourceDescriptor>,
    device: Option<&DiscoveredDevice>,
    input_mode: Option<CaptureDeviceKind>,
) -> Resolution {
    let max_lines = cerastream_hal::profile(platform)
        .capabilities()
        .max_resolution
        .height;
    let offered: Vec<Resolution> =
        match source.filter(|source| !source.supports_resolution_override) {
            Some(fixed) => config_mapping::resolution_from_label(fixed.default_resolution)
                .into_iter()
                .collect(),
            None => LADDER
                .into_iter()
                .filter(|rung| rung.dims().1 <= max_lines)
                .collect(),
        };
    let offered = match device.and_then(|device| device_rungs(device, input_mode)) {
        None => offered,
        Some((rungs, rates)) => match (rungs.as_slice(), rates.len()) {
            ([ceiling], 1) => offered
                .into_iter()
                .filter(|rung| rung.dims().1 <= ceiling.dims().1)
                .collect(),
            _ => offered
                .into_iter()
                .filter(|rung| rungs.contains(rung))
                .collect(),
        },
    };
    snap(&offered)
}

/// The ladder rungs and frame-rate rungs of `device`'s modes in the format it is
/// captured in, read from the wire caps the way CeraUI's `groupDeviceCaps` reads
/// them (a size snaps down to its rung by height); `None` with no sized mode.
fn device_rungs(
    device: &DiscoveredDevice,
    input_mode: Option<CaptureDeviceKind>,
) -> Option<(Vec<Resolution>, Vec<Framerate>)> {
    let modes = current_modes(device, |_| DvProbe::NoSignal, |_| DeliverableModes::Unknown);
    let media_type = input_mode
        .and_then(family_from_wire_kind)
        .or_else(|| capture_family_from_caps(&device.caps_summary))
        .map(family_media_type);
    let captured: Vec<_> = modes
        .iter()
        .filter(|mode| media_type.is_none_or(|media| mode.media_type == media))
        .cloned()
        .collect();
    let scoped = if captured.is_empty() { modes } else { captured };
    let mut found: Option<(Vec<Resolution>, Vec<Framerate>)> = None;
    for cap in caps_for(&scoped).unwrap_or_default() {
        let (Some(_), Some(height)) = (cap.width, cap.height) else {
            continue;
        };
        let (rungs, rates) = found.get_or_insert_with(Default::default);
        let rung = LADDER
            .into_iter()
            .rev()
            .find(|rung| height >= rung.dims().1);
        if let Some(rung) = rung.filter(|rung| !rungs.contains(rung)) {
            rungs.push(rung);
        }
        let rate = cap
            .framerate
            .as_deref()
            .and_then(rate_value)
            .and_then(|fps| config_mapping::framerate_from_wire(fps).ok());
        if let Some(rate) = rate.filter(|rate| !rates.contains(rate)) {
            rates.push(rate);
        }
    }
    found
}

fn snap(offered: &[Resolution]) -> Resolution {
    if offered.contains(&SEED) {
        return SEED;
    }
    let lines = |rung: &&Resolution| rung.dims().1;
    let seed = SEED.dims().1;
    offered
        .iter()
        .filter(|rung| lines(rung) < seed)
        .max_by_key(lines)
        .or_else(|| {
            offered
                .iter()
                .filter(|rung| lines(rung) > seed)
                .min_by_key(lines)
        })
        .copied()
        .unwrap_or(SEED)
}
