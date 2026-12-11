//! What modes a device has RIGHT NOW, as opposed to what it enumerated.
//!
//! Two independent narrowings run per `list-devices`, both here, because both
//! answer the same question the raw caps walk gets wrong: a v4l2 enumeration
//! reports what a device *claims*, and for two whole device classes that claim
//! is not a capability.

use cerastream_core::sources::{
    any_degenerate, refine_deliverable, refine_entries, CapsEntry, DeliverableModes, DeviceKind,
    DiscoveredDevice, DvProbe,
};

/// A device's probed modes with v4l2 range BOUNDS replaced by the signal it is
/// actually carrying, then narrowed to what the capture element will accept.
///
/// An HDMI receiver has no discrete modes to enumerate — its mode is whatever the
/// cable carries — so GStreamer reports the driver's declared `[min, max]` bounds
/// instead (`32768x32768`, `0/1`, `2147483647/1` on `rk_hdmirx`). Those are not
/// modes: reported as-is they clamp to a nonsense 4K ceiling with an EMPTY
/// framerate half. `VIDIOC_QUERY_DV_TIMINGS` answers what the ranges cannot, and
/// runs here — per `list-devices`, not once at discovery — so replugging a
/// different signal is reflected on the next enumeration. A device with honest
/// discrete caps is never opened: that probe is gated on [`any_degenerate`].
///
/// A UVC camera's advertised ladder is not a promise either. The DJI Osmo Pocket
/// 3 advertises 4K@60/50/48 and `gstlibuvch264src` refuses all three on its
/// vid:pid quirk row, so the element is asked which advertised modes it will
/// actually accept. That exclusion used to be visible only inside the element's
/// `negotiate()`, which is why `list-devices` kept offering modes the element was
/// guaranteed to reject. [`refine_deliverable`] keeps the advertised ladder
/// whenever the element gives no verdict.
pub(crate) fn current_modes(
    device: &DiscoveredDevice,
    probe: impl Fn(&str) -> DvProbe,
    deliverable: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> Vec<CapsEntry> {
    let advertised = dv_refined_modes(device, probe);
    refine_deliverable(&advertised, &deliverable(device))
}

/// The verdict a host with no capture plugin installed gives. Projection tests
/// inject it so their expectations never depend on whether `libuvch264src`
/// happens to be present on the machine running them.
#[cfg(test)]
pub(crate) fn no_deliverable_verdict(_device: &DiscoveredDevice) -> DeliverableModes {
    DeliverableModes::Unknown
}

fn dv_refined_modes(device: &DiscoveredDevice, probe: impl Fn(&str) -> DvProbe) -> Vec<CapsEntry> {
    if device.kind != DeviceKind::Video || !any_degenerate(&device.caps_entries) {
        return device.caps_entries.clone();
    }
    let Some(path) = device.path.as_deref() else {
        return device.caps_entries.clone();
    };
    let sample = device.dv_timings.clone().unwrap_or_else(|| probe(path));
    refine_entries(&device.caps_entries, &sample)
}
