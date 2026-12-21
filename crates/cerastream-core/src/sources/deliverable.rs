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
//!
//! # Scoping — why a verdict is not a whole-list replacement
//!
//! A dual-format camera carries several INDEPENDENT ladders on one node,
//! selected by `VIDIOC_S_FMT` pixelformat, and `libuvch264src` judges only the
//! compressed ones. The Osmo's board-measured ladders differ in exactly the way
//! that makes this load-bearing: H.264 advertises `3840x2160@60/50/48` and
//! MJPEG does not, so the two halves are not interchangeable and neither may
//! answer for the other.
//!
//! A verdict therefore carries the media types it was ASKED about
//! ([`DeliverableVerdict`]) and refinement rewrites only those. Everything else
//! survives byte-identical. That closes cross-mode bleed in both directions
//! structurally rather than by review: an H.264 quirk cannot subtract an MJPEG
//! mode, and an element answering with a media type outside its scope cannot
//! inject one.

use super::device::CapsEntry;

/// The media types `libuvch264src` negotiates. Anything else a camera advertises
/// (MJPEG, raw) is reached through a different element and is left alone.
const UVC_COMPRESSED: [&str; 2] = ["video/x-h264", "video/x-h265"];

/// A capture element's answer, together with the media types it was asked
/// about. The pairing is the whole point: an answer alone cannot say which
/// ladders it speaks for, and one that is allowed to speak for all of them
/// deletes the ladders it never judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverableVerdict {
    scope: Vec<String>,
    accepted: Vec<CapsEntry>,
}

impl DeliverableVerdict {
    /// Pair an answer with its scope, dropping any accepted entry naming a
    /// media type outside it — so an element that answers about something it
    /// was never asked cannot reach the projection at all.
    #[must_use]
    pub fn new(scope: &[&str], accepted: Vec<CapsEntry>) -> Self {
        let scope: Vec<String> = scope.iter().map(|m| (*m).to_string()).collect();
        let accepted = accepted
            .into_iter()
            .filter(|entry| scope.contains(&entry.media_type))
            .collect();
        Self { scope, accepted }
    }

    /// Whether this verdict positively answers for `media_type`.
    ///
    /// In scope AND non-empty: a media type the element was asked about but
    /// returned nothing for is NOT a verdict that it has no modes, and applying
    /// the module's asymmetry per media type keeps its advertised ladder.
    #[must_use]
    pub fn judges(&self, media_type: &str) -> bool {
        self.scope.iter().any(|m| m == media_type)
            && self.accepted.iter().any(|e| e.media_type == media_type)
    }

    fn accepted_for<'a>(&'a self, media_type: &'a str) -> impl Iterator<Item = &'a CapsEntry> {
        self.accepted
            .iter()
            .filter(move |e| e.media_type == media_type)
    }
}

/// The capture element's verdict on a device's advertised mode ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliverableModes {
    /// No verdict available — the plugin is not installed, the device is not a
    /// UVC-compressed camera, or it reports no USB ids. The advertised ladder
    /// stands unchanged.
    Unknown,
    /// The modes the element will accept, replacing the advertised ones OF THE
    /// MEDIA TYPES IT JUDGED and no others.
    Accepted(DeliverableVerdict),
}

impl DeliverableModes {
    #[must_use]
    pub fn accepted(scope: &[&str], accepted: Vec<CapsEntry>) -> Self {
        Self::Accepted(DeliverableVerdict::new(scope, accepted))
    }
}

/// Narrow an advertised ladder to what the capture element will accept,
/// PER MEDIA TYPE.
///
/// [`DeliverableModes::Unknown`] returns the entries untouched: absence of a
/// verdict is never evidence that a mode is undeliverable. A judged media type
/// is replaced wholesale at the position of its first advertised entry, so the
/// advertised ordering — which `modes[0]` precedence depends on — is preserved.
#[must_use]
pub fn refine_deliverable(entries: &[CapsEntry], modes: &DeliverableModes) -> Vec<CapsEntry> {
    let DeliverableModes::Accepted(verdict) = modes else {
        return entries.to_vec();
    };
    let mut out: Vec<CapsEntry> = Vec::with_capacity(entries.len());
    let mut spliced: Vec<&str> = Vec::new();
    for entry in entries {
        if !verdict.judges(&entry.media_type) {
            out.push(entry.clone());
            continue;
        }
        if spliced.iter().any(|m| *m == entry.media_type) {
            continue;
        }
        spliced.push(&entry.media_type);
        out.extend(verdict.accepted_for(&entry.media_type).cloned());
    }
    out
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
    use super::{is_uvc_compressed, parse_usb_id, DeliverableModes, UVC_COMPRESSED};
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

        DeliverableModes::accepted(&UVC_COMPRESSED, caps_to_entries(&filtered))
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
            refine_deliverable(
                &advertised,
                &DeliverableModes::accepted(&["video/x-h264"], accepted.clone())
            ),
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

    /// The DJI Osmo Pocket 3's REAL `/dev/video1` ladder, read off the shipping
    /// board on 2026-07-31 (`v4l2-ctl --list-formats-ext`). Both media types
    /// carry the same five geometries, and H.264 carries `3840x2160@60/50/48`
    /// that MJPEG does NOT — the asymmetry every ladder-separation claim below
    /// is measured against. No invented mode appears here.
    fn osmo_advertised() -> Vec<CapsEntry> {
        vec![
            jpeg(1280, 720, &["30/1", "25/1"]),
            jpeg(1920, 1080, &["30/1", "25/1", "24/1"]),
            jpeg(720, 1280, &["30/1", "25/1"]),
            jpeg(1080, 1920, &["30/1", "25/1", "24/1"]),
            jpeg(3840, 2160, &["30/1", "25/1", "24/1"]),
            h264(1280, 720, &["30/1", "25/1"]),
            h264(1920, 1080, &["30/1", "25/1", "24/1"]),
            h264(720, 1280, &["30/1", "25/1"]),
            h264(1080, 1920, &["30/1", "25/1", "24/1"]),
            h264(
                3840,
                2160,
                &["60/1", "50/1", "48/1", "30/1", "25/1", "24/1"],
            ),
        ]
    }

    /// What `gstlibuvch264src`'s quirk filter really answers for `2ca3:0023`:
    /// the advertised H.264 ladder minus `3840x2160@60/50/48`. Board-confirmed
    /// on the LIVE engine — its `list-devices` reports 13 H.264 modes where the
    /// v4l2 node advertises 16.
    fn osmo_h264_verdict() -> Vec<CapsEntry> {
        vec![
            h264(1280, 720, &["30/1", "25/1"]),
            h264(1920, 1080, &["30/1", "25/1", "24/1"]),
            h264(720, 1280, &["30/1", "25/1"]),
            h264(1080, 1920, &["30/1", "25/1", "24/1"]),
            h264(3840, 2160, &["30/1", "25/1", "24/1"]),
        ]
    }

    fn jpeg(width: u32, height: u32, rates: &[&str]) -> CapsEntry {
        let mut entry = CapsEntry::new("image/jpeg").dims(width, height);
        for rate in rates {
            entry = entry.framerate(rate);
        }
        entry
    }

    fn of_type<'a>(entries: &'a [CapsEntry], media_type: &str) -> Vec<&'a CapsEntry> {
        entries
            .iter()
            .filter(|e| e.media_type == media_type)
            .collect()
    }

    /// THE ladder-separation property. `libuvch264src` judges H.264/H.265 and
    /// nothing else, so its verdict must leave the MJPEG half of a dual-format
    /// camera byte-identical to what the v4l2 node advertised.
    ///
    /// A whole-list replacement cannot express that: it deletes every mode the
    /// element never judged, which on the Osmo is its ENTIRE 13-mode MJPEG
    /// ladder — the exact "MJPEG vanishes" failure this scoping exists to
    /// prevent.
    #[test]
    fn an_h264_verdict_never_touches_the_mjpeg_ladder() {
        let advertised = osmo_advertised();
        let refined = refine_deliverable(
            &advertised,
            &DeliverableModes::accepted(&["video/x-h264"], osmo_h264_verdict()),
        );

        assert_eq!(
            of_type(&refined, "image/jpeg"),
            of_type(&advertised, "image/jpeg"),
            "the MJPEG ladder must survive an H.264-only verdict verbatim",
        );
    }

    /// The other direction: the H.264 half really is narrowed, so the scoping
    /// above cannot be satisfied by simply refusing to filter anything.
    #[test]
    fn the_judged_media_type_really_is_narrowed() {
        let refined = refine_deliverable(
            &osmo_advertised(),
            &DeliverableModes::accepted(&["video/x-h264"], osmo_h264_verdict()),
        );

        let quirked = of_type(&refined, "video/x-h264");
        assert_eq!(quirked.len(), 5, "five H.264 geometries, as advertised");
        assert!(
            !quirked
                .iter()
                .any(|e| e.framerates.iter().any(|f| f == "60/1")),
            "the vid:pid quirk excludes 3840x2160@60 and it must be gone",
        );
    }

    /// No mode may appear under a media type the device never advertised it
    /// under. Stated as a whole-list property so it also catches a verdict
    /// spliced into the wrong position.
    #[test]
    fn no_mode_crosses_between_media_types() {
        let advertised = osmo_advertised();
        let refined = refine_deliverable(
            &advertised,
            &DeliverableModes::accepted(&["video/x-h264"], osmo_h264_verdict()),
        );

        for entry in &refined {
            assert!(
                advertised.iter().any(|a| a.media_type == entry.media_type
                    && a.width == entry.width
                    && a.height == entry.height),
                "{entry:?} names a geometry the device never advertised under that media type",
            );
        }
    }

    /// The element is asked ONLY about the media types it negotiates, so an
    /// answer naming any other one is not a verdict — it is a bug in the
    /// element, and honouring it would inject phantom MJPEG modes from an
    /// H.264-path probe. Dropped by construction rather than by review.
    #[test]
    fn an_out_of_scope_answer_cannot_inject_a_foreign_media_type() {
        let advertised = osmo_advertised();
        let mut answer = osmo_h264_verdict();
        answer.push(jpeg(4096, 2160, &["120/1"]));

        let refined = refine_deliverable(
            &advertised,
            &DeliverableModes::accepted(&["video/x-h264"], answer),
        );

        assert_eq!(
            of_type(&refined, "image/jpeg"),
            of_type(&advertised, "image/jpeg"),
            "an out-of-scope structure must not reach the MJPEG ladder",
        );
    }

    /// The module's asymmetry, per media type: a type the element was asked
    /// about but answered NOTHING for keeps its advertised ladder. Reporting a
    /// healthy camera as having no H.265 at all would be a worse defect than
    /// reporting one mode too many.
    #[test]
    fn a_judged_media_type_with_an_empty_answer_keeps_its_advertised_ladder() {
        let advertised = vec![
            h264(1920, 1080, &["30/1"]),
            CapsEntry::new("video/x-h265")
                .dims(1920, 1080)
                .framerate("30/1"),
        ];
        let refined = refine_deliverable(
            &advertised,
            &DeliverableModes::accepted(
                &["video/x-h264", "video/x-h265"],
                vec![h264(1920, 1080, &["30/1"])],
            ),
        );

        assert_eq!(
            of_type(&refined, "video/x-h265"),
            of_type(&advertised, "video/x-h265"),
            "an unanswered media type is not a verdict that it has no modes",
        );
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
