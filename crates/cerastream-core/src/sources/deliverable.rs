//! What a capture device will actually DELIVER, as opposed to what it
//! advertises.
//!
//! A UVC camera's descriptor ladder is not a promise. The DJI Osmo Pocket 3
//! advertises `3840x2160@60/50/48` and streams none of them; `gstlibuvch264src`
//! carries a vid:pid quirk row that excludes those rates, so its `negotiate()`
//! refuses the mode outright (board evidence, 2026-07-30: twelve requests for
//! `3840x2160@50`, twelve `Unable to negotiate common caps`, no other request
//! shape affected).
//!
//! That exclusion used to live ONLY inside `negotiate()`. Discovery walked the
//! raw v4l2 ladder, so `list-devices` advertised the phantom rates and an
//! operator could pick a mode the element was guaranteed to reject. This module
//! closes that split by asking the capture element itself which of the
//! advertised modes it will accept.
//!
//! The rule is deliberately asymmetric: an unavailable verdict keeps the
//! advertised ladder ([`DeliverableModes::Unknown`]). Silently reporting NO
//! modes for a healthy camera would be a worse defect than reporting one too
//! many, so the filter may only ever REMOVE modes it has a positive answer for.

use super::device::CapsEntry;

/// The media types `libuvch264src` negotiates. Anything else a camera advertises
/// (MJPEG, raw) is reached through a different element and is left alone.
const UVC_COMPRESSED: [&str; 2] = ["video/x-h264", "video/x-h265"];

/// The capture element's verdict on a device's advertised mode ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliverableModes {
    /// No verdict available — the plugin is not installed, the device is not a
    /// UVC-compressed camera, or it reports no USB ids. The advertised ladder
    /// stands unchanged.
    Unknown,
    /// The modes the element will accept, replacing the advertised ones.
    Accepted(Vec<CapsEntry>),
}

/// Narrow an advertised ladder to what the capture element will accept.
///
/// [`DeliverableModes::Unknown`] returns the entries untouched: absence of a
/// verdict is never evidence that a mode is undeliverable.
#[must_use]
pub fn refine_deliverable(entries: &[CapsEntry], modes: &DeliverableModes) -> Vec<CapsEntry> {
    match modes {
        DeliverableModes::Unknown => entries.to_vec(),
        DeliverableModes::Accepted(accepted) => accepted.clone(),
    }
}

/// Is this a media type `libuvch264src` negotiates, and therefore one the quirk
/// exclusion applies to?
#[must_use]
pub fn is_uvc_compressed(media_type: &str) -> bool {
    UVC_COMPRESSED.contains(&media_type)
}

/// A USB id as the quirk table keys them, from the `0x2CA3` / `2ca3` spellings
/// providers use interchangeably.
#[must_use]
pub fn parse_usb_id(id: Option<&str>) -> Option<u32> {
    let id = id?.trim().trim_start_matches("0x").trim_start_matches("0X");
    u32::from_str_radix(id, 16).ok()
}

#[cfg(feature = "gst")]
pub use probe::{probe_deliverable_modes, DELIVERABLE_FILTER_SIGNAL, UVC_SOURCE_FACTORY};

#[cfg(feature = "gst")]
mod probe {
    use super::{is_uvc_compressed, parse_usb_id, DeliverableModes};
    use crate::sources::device::{CapsEntry, DeviceKind, DiscoveredDevice};
    use crate::sources::monitor::caps_to_entries;
    use gstreamer as gst;
    use gstreamer::prelude::*;

    pub const UVC_SOURCE_FACTORY: &str = "libuvch264src";

    /// The element's stateless quirk filter. Pure caps arithmetic: it does NOT
    /// open the camera, which is what makes it safe to run per enumeration —
    /// opening a UVC device through libuvc detaches `uvcvideo` and destroys
    /// `/dev/videoN` for seconds.
    pub const DELIVERABLE_FILTER_SIGNAL: &str = "filter-deliverable-caps";

    /// Ask `libuvch264src` which of a device's advertised compressed modes it
    /// will accept.
    ///
    /// Returns [`DeliverableModes::Unknown`] on every path where no confident
    /// answer exists, so a missing plugin or an unrecognised device can never
    /// subtract modes.
    #[must_use]
    pub fn probe_deliverable_modes(device: &DiscoveredDevice) -> DeliverableModes {
        if device.kind != DeviceKind::Video {
            return DeliverableModes::Unknown;
        }
        let (Some(vendor_id), Some(product_id)) = (
            parse_usb_id(device.platform_hints.vendor_id.as_deref()),
            parse_usb_id(device.platform_hints.product_id.as_deref()),
        ) else {
            return DeliverableModes::Unknown;
        };
        if !device
            .caps_entries
            .iter()
            .any(|e| is_uvc_compressed(&e.media_type))
        {
            return DeliverableModes::Unknown;
        }
        let Some(advertised) = compressed_caps(&device.caps_entries) else {
            return DeliverableModes::Unknown;
        };
        let Some(filtered) = emit_filter(&advertised, vendor_id, product_id) else {
            return DeliverableModes::Unknown;
        };

        DeliverableModes::Accepted(merge(&device.caps_entries, &caps_to_entries(&filtered)))
    }

    /// Instantiate the element and emit its filter. `None` whenever the plugin is
    /// absent, too old to carry the signal, or does not answer with caps.
    ///
    /// The signal is looked up before it is emitted: a device shipping a plugin
    /// that predates this contract must degrade to the advertised ladder, not
    /// abort the enumeration.
    fn emit_filter(advertised: &gst::Caps, vendor_id: u32, product_id: u32) -> Option<gst::Caps> {
        let element = gst::ElementFactory::make(UVC_SOURCE_FACTORY).build().ok()?;
        gst::glib::subclass::signal::SignalId::lookup(DELIVERABLE_FILTER_SIGNAL, element.type_())?;
        Some(element.emit_by_name::<gst::Caps>(
            DELIVERABLE_FILTER_SIGNAL,
            &[advertised, &vendor_id, &product_id],
        ))
    }

    /// The compressed half of an advertised ladder as `GstCaps`. `None` when
    /// nothing could be expressed, so the caller keeps the advertised ladder.
    fn compressed_caps(entries: &[CapsEntry]) -> Option<gst::Caps> {
        let mut caps = gst::Caps::new_empty();
        {
            let caps = caps.get_mut()?;
            for entry in entries.iter().filter(|e| is_uvc_compressed(&e.media_type)) {
                let Some(structure) = entry_to_structure(entry) else {
                    continue;
                };
                caps.append_structure(structure);
            }
        }
        (!caps.is_empty()).then_some(caps)
    }

    /// One advertised mode as a caps structure. `None` when the entry carries no
    /// geometry, because a structure the element cannot judge must not be sent
    /// through the filter as if it could.
    fn entry_to_structure(entry: &CapsEntry) -> Option<gst::Structure> {
        let (width, height) = (entry.width?, entry.height?);
        let mut builder = gst::Structure::builder(entry.media_type.as_str())
            .field("width", i32::try_from(width).ok()?)
            .field("height", i32::try_from(height).ok()?);

        let rates: Vec<gst::Fraction> = entry
            .framerates
            .iter()
            .filter_map(|f| parse_fraction(f))
            .collect();
        if !rates.is_empty() {
            builder = builder.field("framerate", gst::List::new(rates));
        }
        Some(builder.build())
    }

    fn parse_fraction(text: &str) -> Option<gst::Fraction> {
        let (numer, denom) = text.split_once('/')?;
        Some(gst::Fraction::new(
            numer.trim().parse().ok()?,
            denom.trim().parse().ok()?,
        ))
    }

    /// Put the filtered compressed modes back alongside the entries the element
    /// never judged, preserving the advertised order so the projection stays
    /// deterministic.
    fn merge(advertised: &[CapsEntry], filtered: &[CapsEntry]) -> Vec<CapsEntry> {
        let mut out: Vec<CapsEntry> = Vec::with_capacity(advertised.len());
        let mut filtered_taken = false;
        for entry in advertised {
            if !is_uvc_compressed(&entry.media_type) {
                out.push(entry.clone());
                continue;
            }
            if !filtered_taken {
                filtered_taken = true;
                out.extend(filtered.iter().cloned());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h264(width: u32, height: u32, rates: &[&str]) -> CapsEntry {
        let mut entry = CapsEntry::new("video/x-h264").dims(width, height);
        for rate in rates {
            entry = entry.framerate(rate);
        }
        entry
    }

    /// An unknown verdict must never subtract a mode. A camera whose plugin is
    /// missing has to keep offering everything it advertises, or the fix for
    /// "too many modes" becomes an outage.
    #[test]
    fn an_unknown_verdict_keeps_the_advertised_ladder() {
        let advertised = vec![h264(3840, 2160, &["60/1", "30/1"])];
        assert_eq!(
            refine_deliverable(&advertised, &DeliverableModes::Unknown),
            advertised
        );
    }

    #[test]
    fn an_accepted_verdict_replaces_the_advertised_ladder() {
        let advertised = vec![h264(3840, 2160, &["60/1", "30/1"])];
        let accepted = vec![h264(3840, 2160, &["30/1"])];
        assert_eq!(
            refine_deliverable(&advertised, &DeliverableModes::Accepted(accepted.clone())),
            accepted
        );
    }

    /// Only the media types `libuvch264src` negotiates are in scope; MJPEG and
    /// raw are reached through a different element and must not be filtered by a
    /// quirk that describes the H.264 path.
    #[test]
    fn only_the_compressed_uvc_media_types_are_in_scope() {
        assert!(is_uvc_compressed("video/x-h264"));
        assert!(is_uvc_compressed("video/x-h265"));
        assert!(!is_uvc_compressed("image/jpeg"));
        assert!(!is_uvc_compressed("video/x-raw"));
    }

    /// Providers spell the same id `0x2CA3`, `2CA3` and `2ca3`; the quirk table
    /// keys on the number, so all three must resolve to it.
    #[test]
    fn usb_ids_parse_in_every_spelling_providers_use() {
        assert_eq!(parse_usb_id(Some("0x2CA3")), Some(0x2ca3));
        assert_eq!(parse_usb_id(Some("2ca3")), Some(0x2ca3));
        assert_eq!(parse_usb_id(Some(" 0X0023 ")), Some(0x0023));
        assert_eq!(parse_usb_id(Some("")), None);
        assert_eq!(parse_usb_id(Some("nonsense")), None);
        assert_eq!(parse_usb_id(None), None);
    }
}
