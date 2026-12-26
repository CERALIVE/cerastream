//! The resolution a capture Start encodes when it carries none: what CeraUI's
//! encoder dialog shows for the source (`seededAxisSelection` in CeraUI's
//! `ValidationAdapter.ts`), so the dialog and the stream agree.
//!
//! The dialog seeds 1080p and keeps it when the source offers it, else takes the
//! nearest offered size below, else above, else keeps 1080p. The offer is the
//! platform's size ladder (only the advertised default for a source that takes no
//! size override), narrowed by the device's modes in the format it is captured
//! in ([`offered_rungs`]); no modes narrow nothing.
//!
//! An ENCODE size only: the capture leg is not told to use it, so a camera
//! negotiates exactly as it does with no size. Nothing here opens a device: the
//! modes are what `list-devices` reports for a device it may not open, with an
//! HDMI receiver's last discovered signal (none means unknown, never the
//! driver's 32768x32768 range bound).

use cerastream_core::graph::{config_mapping, Framerate, Resolution};
use cerastream_core::sources::{DeliverableModes, DiscoveredDevice, DvProbe};
use cerastream_hal::{HardwareKind, VideoSourceDescriptor};
use cerastream_ipc::messages::{CaptureDeviceKind, SourceOrientation};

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

/// `orientation` is the one `device` is opened in, if any.
pub(crate) fn capture_default_resolution(
    platform: HardwareKind,
    source: Option<&VideoSourceDescriptor>,
    device: Option<&DiscoveredDevice>,
    input_mode: Option<CaptureDeviceKind>,
    orientation: Option<SourceOrientation>,
) -> Resolution {
    let max_lines = cerastream_hal::profile(platform)
        .capabilities()
        .max_resolution
        .height;
    let mut offered: Vec<Resolution> =
        match source.filter(|source| !source.supports_resolution_override) {
            Some(fixed) => config_mapping::resolution_from_label(fixed.default_resolution)
                .into_iter()
                .collect(),
            None => LADDER
                .into_iter()
                .filter(|rung| rung.dims().1 <= max_lines)
                .collect(),
        };
    let modes = device.map_or_else(Vec::new, |device| device_modes(device, input_mode));
    if !modes.is_empty() {
        let rungs = offered_rungs(&modes, orientation);
        offered.retain(|rung| rungs.contains(rung));
    }
    snap(&offered)
}

struct Mode {
    size: (u32, u32),
    /// `None` for a rate that is no setting.
    rate: Option<Framerate>,
    raw: bool,
}

/// The sized modes of `device` in the format it is captured in, read from the wire
/// caps the way CeraUI's `groupDeviceCaps` reads them.
fn device_modes(device: &DiscoveredDevice, input_mode: Option<CaptureDeviceKind>) -> Vec<Mode> {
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
    caps_for(&scoped)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|cap| {
            Some(Mode {
                size: cap.width.zip(cap.height)?,
                rate: cap
                    .framerate
                    .as_deref()
                    .and_then(rate_value)
                    .and_then(|fps| config_mapping::framerate_from_wire(fps).ok()),
                raw: cap.media_type.is_none_or(|media| media == "video/x-raw"),
            })
        })
        .collect()
}

/// The rungs CeraUI offers for `modes` (`modesByTier` and `orientedOutputCaps` in
/// `@ceraui/rpc`).
///
/// A USB camera is asked for exactly the pixels of a rung, so only a mode with those
/// serves it: 1600x1200 is not 1080p. If it has none of the rungs at a rate that can
/// be set, each mode counts by its short side. Raw video is scaled, so its height
/// counts, and a single signal caps the ladder. A camera opened in an orientation
/// takes its best mode within the rung, so every rung that one of them fits is offered.
fn offered_rungs(modes: &[Mode], orientation: Option<SourceOrientation>) -> Vec<Resolution> {
    if let Some(orientation) = orientation {
        let portrait = orientation == SourceOrientation::Portrait;
        let fits = |rung: &Resolution| {
            let (long, short) = rung.dims();
            modes.iter().any(|&Mode { size: (w, h), .. }| {
                (h > w) == portrait && w.max(h) <= long && w.min(h) <= short
            })
        };
        return LADDER.into_iter().filter(fits).collect();
    }
    let exact = |mode: &Mode| LADDER.into_iter().find(|rung| rung.dims() == mode.size);
    let reached = |lines: u32| LADDER.into_iter().rfind(|rung| rung.dims().1 <= lines);
    let has_exact = modes
        .iter()
        .any(|mode| !mode.raw && mode.rate.is_some() && exact(mode).is_some());
    let served: Vec<Resolution> = modes
        .iter()
        .filter_map(|mode| match mode.size {
            (_, height) if mode.raw => reached(height),
            _ if has_exact => exact(mode),
            (width, height) => reached(width.min(height)),
        })
        .collect();
    let mut rates = modes.iter().filter_map(|mode| mode.rate);
    match (served.first(), rates.next()) {
        (Some(signal), Some(rate))
            if modes.iter().any(|mode| mode.raw)
                && served.iter().all(|rung| rung == signal)
                && rates.all(|other| other == rate) =>
        {
            LADDER
                .into_iter()
                .filter(|rung| rung.dims().1 <= signal.dims().1)
                .collect()
        }
        _ => served,
    }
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
