//! A device's per-`media_type` mode ladders, and why a re-observation may never
//! erase one.
//!
//! A dual-format camera carries one INDEPENDENT ladder per advertised
//! `media_type` — the DJI Osmo Pocket 3 offers `image/jpeg` and `video/x-h264`
//! on the same `/dev/video1`, selected by `VIDIOC_S_FMT` pixelformat. Discovery
//! records both on [`DiscoveredDevice::caps_entries`], and the `list-devices`
//! projection splits them back apart; nothing re-walks v4l2 to answer a
//! `list-devices`.
//!
//! That caching is not an optimization, it is the only thing that works. This
//! is the same hazard [`physical_group`](super::physical_group) documents, one
//! level up. Measured on the shipping board, 2026-07-31, while the engine held
//! the Osmo open through libuvc for an H.264 preview:
//!
//! ```text
//! /dev/video1                  -> No such file or directory
//! /dev/video2                  -> No such file or directory
//! /sys/class/video4linux/      -> video0 (only the HDMI-RX remains)
//! /sys/bus/usb/drivers/uvcvideo -> no 9-1 binding (driver fully detached)
//! v4l2-ctl --list-formats-ext -d /dev/video1 -> Cannot open device
//! ```
//!
//! So a re-enumeration landing inside the hold window can enumerate NO format
//! at all. The record it produces is fresher, and emphatically not more
//! complete: letting it win erases BOTH ladders of the very camera the operator
//! is streaming from, and the MJPEG modes disappear from a device that is still
//! listed and still working.
//!
//! Hence [`carry_mode_ladders`], and hence its asymmetry: a fresh observation
//! may UPDATE a ladder — the hardware really is the authority on what it offers
//! — but it may never ERASE one. Only a real removal, which drops the record
//! outright, clears them. The rule runs PER MEDIA TYPE, because a node caught
//! part-way through re-registering answers for some formats and not others, and
//! a whole-list rule would let an H.264-only re-read delete the MJPEG half.

use super::device::{CapsEntry, CapsSummary, DiscoveredDevice};

/// Carry forward the ladders a RE-observation of the same device lost.
///
/// Applied per `media_type`: one the fresh observation enumerated wins outright,
/// one it did not is restored from `previous`. Restored ladders are appended
/// after the freshly-observed ones, so a device that still enumerates normally
/// keeps its advertised ordering — which `modes[0]` precedence depends on —
/// byte-identical.
pub fn carry_mode_ladders(fresh: &mut DiscoveredDevice, previous: &DiscoveredDevice) {
    let observed = fresh.caps_entries.len();
    for (index, entry) in previous.caps_entries.iter().enumerate() {
        if advertises(&fresh.caps_entries[..observed], &entry.media_type) {
            continue;
        }
        if let Some(detail) = previous.caps_details.get(&index) {
            fresh
                .caps_details
                .insert(fresh.caps_entries.len(), detail.clone());
        }
        fresh.caps_entries.push(entry.clone());
    }
    if fresh.caps_entries.len() == observed {
        return;
    }
    fresh.caps_summary = CapsSummary::from_entries(&fresh.caps_entries);
}

fn advertises(entries: &[CapsEntry], media_type: &str) -> bool {
    entries.iter().any(|entry| entry.media_type == media_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Osmo's two ladders as `/dev/video1` really enumerates them
    /// (2026-07-31). H.264 carries `3840x2160@60/50/48` that MJPEG does not, so
    /// neither half can stand in for the other.
    fn osmo() -> Vec<CapsEntry> {
        vec![
            entry("image/jpeg", 3840, 2160, &["30/1", "25/1", "24/1"]),
            entry("video/x-h264", 3840, 2160, &["60/1", "30/1"]),
        ]
    }

    fn entry(media_type: &str, width: u32, height: u32, rates: &[&str]) -> CapsEntry {
        let mut entry = CapsEntry::new(media_type).dims(width, height);
        for rate in rates {
            entry = entry.framerate(rate);
        }
        entry
    }

    fn device(entries: Vec<CapsEntry>) -> DiscoveredDevice {
        let summary = CapsSummary::from_entries(&entries);
        let mut device =
            DiscoveredDevice::video("DJIPocket3", "/dev/video1").with_caps_entries(entries);
        device.caps_summary = summary;
        device
    }

    /// The measured hold window: the node is gone, so the re-read enumerates
    /// nothing. Both ladders must survive it.
    #[test]
    fn an_observation_that_enumerated_nothing_erases_neither_ladder() {
        let mut fresh = device(Vec::new());
        carry_mode_ladders(&mut fresh, &device(osmo()));

        assert_eq!(fresh.caps_entries, osmo());
    }

    /// A node caught part-way through re-registering answers for some formats
    /// and not others. A whole-list rule would accept this as complete and
    /// silently delete the MJPEG half.
    #[test]
    fn a_partial_re_read_keeps_the_media_types_it_did_not_answer_for() {
        let h264_only = vec![entry("video/x-h264", 3840, 2160, &["60/1", "30/1"])];
        let mut fresh = device(h264_only.clone());
        carry_mode_ladders(&mut fresh, &device(osmo()));

        assert_eq!(fresh.caps_entries[0], h264_only[0], "the fresh read wins");
        assert!(
            fresh
                .caps_entries
                .iter()
                .any(|e| e.media_type == "image/jpeg"),
            "the unanswered ladder is restored: {:?}",
            fresh.caps_entries,
        );
    }

    /// Never refuse an UPDATE. A media type the device did re-enumerate is
    /// reported exactly as observed, or the projection latches a ladder the
    /// hardware no longer offers.
    #[test]
    fn a_re_enumerated_media_type_is_never_overwritten_by_the_cache() {
        let narrowed = vec![entry("image/jpeg", 1920, 1080, &["30/1"])];
        let mut fresh = device(narrowed.clone());
        carry_mode_ladders(&mut fresh, &device(osmo()));

        let jpeg: Vec<&CapsEntry> = fresh
            .caps_entries
            .iter()
            .filter(|e| e.media_type == "image/jpeg")
            .collect();
        assert_eq!(jpeg, vec![&narrowed[0]]);
    }

    /// The steady state — a healthy device re-enumerating identically — must be
    /// a no-op, ordering included.
    #[test]
    fn a_complete_re_read_is_byte_identical() {
        let mut fresh = device(osmo());
        carry_mode_ladders(&mut fresh, &device(osmo()));

        assert_eq!(fresh, device(osmo()));
    }

    /// The summary is what `device_capture_kind` classifies on. A restored
    /// ladder that is missing from it would make the wire `kind` and the
    /// per-mode list disagree about which families the device has.
    #[test]
    fn the_summary_is_rebuilt_from_the_restored_ladders() {
        let mut fresh = device(Vec::new());
        carry_mode_ladders(&mut fresh, &device(osmo()));

        assert_eq!(
            fresh.caps_summary,
            CapsSummary::from_entries(&osmo()),
            "a stale summary would misclassify the device's capture family",
        );
    }

    /// Nothing remembered, nothing to carry.
    #[test]
    fn a_previous_record_with_no_ladders_changes_nothing() {
        let mut fresh = device(osmo());
        carry_mode_ladders(&mut fresh, &device(Vec::new()));

        assert_eq!(fresh, device(osmo()));
    }
}
