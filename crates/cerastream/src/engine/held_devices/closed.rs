//! Cameras this engine has closed for good: a stream that ended or was replaced, a Start that
//! failed, or the idle preview had them open through libuvc. Discovery lists one again only
//! about half a second after its close, so without a record a camera that never left was gone
//! from `list-devices` for that long, and a Start in that time was refused or went without it.
//! A running stream has records of its own for the cameras it knows.

use std::cmp::Reverse;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use cerastream_core::sources::{attachment_stands, DeviceKind, DiscoveredDevice};

use super::{another_camera, beside, renumbered};
use crate::engine::capture::resolve::sysfs_root;
use crate::engine::capture_resilience::recovery_lanes::should_reset_on_added;
use crate::engine::{Engine, Inner, Session};

/// Cameras that are being closed, or were closed a moment ago.
#[derive(Clone, Default)]
pub(in crate::engine) struct Closed {
    cameras: Vec<DiscoveredDevice>,
    /// When the last one was closed. Unset until then.
    at: Arc<OnceLock<Instant>>,
}

/// The record of the last stream and the last Start. The idle preview reads it too, and never
/// takes the engine lock.
pub(in crate::engine) type SharedClosed = Arc<parking_lot::Mutex<Closed>>;

fn has_its_name(row: &DiscoveredDevice, camera: &DiscoveredDevice) -> bool {
    row.kind == camera.kind && row.id == camera.id && !another_camera(row, camera)
}

/// Whether the two are one USB unit, as far as discovery could tell. A camera that was replugged
/// or reset itself is another one.
fn one_unit(row: &DiscoveredDevice, own: &DiscoveredDevice) -> bool {
    let units = row.usb_attachment.as_ref().zip(own.usb_attachment.as_ref());
    units.is_none_or(|(row, own)| row == own)
}

/// `first`, and the cameras that only `then` has. Under two names a camera would be opened
/// twice, so each has one, its first. The other input of a USB device has a name of its own
/// beside it. Of two units that were on one port, both stay: [`beside_closed`] looks which is there.
fn named_once(
    mut first: Vec<DiscoveredDevice>,
    then: &[DiscoveredDevice],
) -> Vec<DiscoveredDevice> {
    let same = |row: &DiscoveredDevice, own: &DiscoveredDevice| {
        let is_own = |other: &DiscoveredDevice| one_unit(other, own) && has_its_name(other, own);
        let beside = || then.iter().any(is_own);
        one_unit(row, own) && (has_its_name(row, own) || renumbered(row, own) && !beside())
    };
    let new = then
        .iter()
        .filter(|row| !first.iter().any(|own| same(row, own)));
    let new: Vec<_> = new.cloned().collect();
    first.extend(new);
    first
}

impl Closed {
    /// The cameras of `before`, and those that came since.
    pub(in crate::engine) fn since(
        before: Vec<DiscoveredDevice>,
        now: &[DiscoveredDevice],
    ) -> Self {
        Self::new(named_once(before, now))
    }

    pub(in crate::engine) fn new(mut cameras: Vec<DiscoveredDevice>) -> Self {
        // Start snapshots include microphones, even on the camera's verified USB unit.
        cameras.retain(|row| row.kind == DeviceKind::Video);
        Self {
            cameras,
            at: Arc::default(),
        }
    }

    /// Nothing has the cameras open any more. Also said of a record that a later one replaced.
    pub(in crate::engine) fn done(&self) {
        self.at.get_or_init(Instant::now);
    }

    /// The cameras, for as long as discovery adding one again is still our own doing.
    pub(in crate::engine) fn recent(&self) -> &[DiscoveredDevice] {
        let at = self.at.get().copied();
        if at.is_some() && should_reset_on_added(Instant::now(), at) {
            return &[];
        }
        &self.cameras
    }

    /// The recent cameras of this record and of the `preview`'s. Discovery can have had one of
    /// them back in between, under another number: it has the name of the later record.
    pub(in crate::engine) fn recent_with(&self, preview: &Self) -> Vec<DiscoveredDevice> {
        let mut records = [self, preview];
        records.sort_by_key(|record| record.at.get().copied().map(Reverse));
        let [later, earlier] = records;
        named_once(later.recent().to_vec(), earlier.recent())
    }
}

/// The row discovery has for `camera` by now, under whatever number.
pub(in crate::engine) fn listed_as<'a>(
    camera: &DiscoveredDevice,
    rows: &[&'a DiscoveredDevice],
) -> Option<&'a DiscoveredDevice> {
    let own = |row: &&DiscoveredDevice| renumbered(row, camera) || has_its_name(row, camera);
    rows.iter().copied().find(own)
}

impl Inner {
    /// `session` is about to close its cameras. The record says when it has.
    pub(in crate::engine) fn closing(&mut self, session: &Session) -> Closed {
        let mut cameras = session.held_devices();
        cameras.extend(session.reopening_devices());
        // A Start that fails has closed cameras no leg of it has.
        let mut closed = self.closed.lock();
        let record = Closed::since(cameras, closed.recent());
        *closed = record.clone();
        record
    }
}

impl Engine {
    /// `rows` [`beside_closed`] ones, but for those the stream knows, or had lost before the
    /// change that is running.
    pub(in crate::engine) fn with_closed(
        &self,
        rows: Vec<DiscoveredDevice>,
    ) -> Vec<DiscoveredDevice> {
        let previewed = self.preview_leg.closed();
        let (picks, closed, known, lost) = {
            let inner = self.inner.lock();
            let known = inner.cameras().routed();
            let picks = inner.start_picks.iter().filter(|pick| pick.listed);
            let picks: Vec<_> = picks.map(|pick| pick.row.clone()).collect();
            let closed = inner.closed.lock().recent_with(&previewed);
            (picks, closed, known, inner.cameras().lost())
        };
        let of_the_stream = |camera: &DiscoveredDevice| {
            let own = |known: &DiscoveredDevice| known.id == camera.id || renumbered(known, camera);
            lost.contains(&camera.id) || known.iter().any(own)
        };
        beside_closed(rows, &picks, &closed, of_the_stream)
    }
}

/// `rows` with the `closed` cameras and the `picks` of the Start that is running, but for those
/// to `skip`. Discovery can have one back under another number, and another camera under its
/// own. A closed one then has its new row, but a pick keeps its name until the stream has it.
/// Only the USB unit discovery verified, read here, so call it without the engine lock, tells
/// the others from an unplug.
pub(in crate::engine) fn beside_closed(
    mut rows: Vec<DiscoveredDevice>,
    picks: &[DiscoveredDevice],
    closed: &[DiscoveredDevice],
    skip: impl Fn(&DiscoveredDevice) -> bool,
) -> Vec<DiscoveredDevice> {
    let root = sysfs_root();
    // The record can have a camera from before it was replugged too. That unit is gone, and must
    // not pass for the one that is there now.
    let there = |cameras: &[DiscoveredDevice]| -> Vec<_> {
        let there = |own: &&DiscoveredDevice| {
            own.kind == DeviceKind::Video && attachment_stands(&root, own)
        };
        cameras.iter().filter(there).cloned().collect()
    };
    let (picks, closed) = (there(picks), there(closed));
    for (at, camera) in picks.iter().chain(&closed).enumerate() {
        if skip(camera) {
            continue;
        }
        // The other input of the same USB device has a name of its own in the record.
        let moved = |row: &DiscoveredDevice| {
            renumbered(row, camera) && !closed.iter().any(|own| has_its_name(row, own))
        };
        if rows.iter().all(|row| !has_its_name(row, camera)) {
            if let Some(row) = rows.iter_mut().find(|row| moved(row)) {
                if at >= picks.len() {
                    continue;
                }
                row.id.clone_from(&camera.id);
            }
        }
        rows = beside(rows, std::slice::from_ref(camera), &closed);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::capture_resilience::recovery_lanes::SELF_CAUSED_ADD_WINDOW_MS;
    use cerastream_core::sources::usb_attachment::UsbAttachment;
    use std::time::Duration;

    #[test]
    fn only_video_survives_a_mixed_close_or_start_snapshot() {
        let camera = DiscoveredDevice::video("camera", "usb:5-1");
        let mic = DiscoveredDevice::audio("mic", "hw:4,0").with_id("alsa_input.usb");
        let mut misleading = camera.clone();
        misleading.kind = cerastream_core::sources::DeviceKind::Audio;
        let before = vec![misleading.clone(), mic.clone()];
        let now = [camera.clone(), mic];
        let video = std::slice::from_ref(&camera);
        assert_eq!(Closed::since(before, &now).recent(), video);
        assert_eq!(Closed::new(now.to_vec()).recent(), video);
        assert_eq!(listed_as(&camera, &[&misleading, &camera]), Some(&camera));
    }

    /// A camera the kernel never takes back is lost in the end, wherever its unit stands.
    #[test]
    fn a_closed_camera_is_kept_until_discovery_has_had_its_time() {
        let mut closed = Closed::new(vec![DiscoveredDevice::video("camera", "/dev/video1")]);
        assert_eq!(closed.recent().len(), 1, "still closing");
        closed.done();
        assert_eq!(closed.recent().len(), 1, "just closed");
        let window = Duration::from_millis(SELF_CAUSED_ADD_WINDOW_MS);
        let long_ago = Instant::now().checked_sub(window).unwrap();
        closed.at = Arc::new(OnceLock::from(long_ago));
        assert!(closed.recent().is_empty());
        closed.done();
        assert!(closed.recent().is_empty(), "closed once");
    }

    /// Discovery had the camera back, under another number, between two closes of it.
    #[test]
    fn a_camera_in_both_records_is_there_once() {
        let record = |ids: &[&str], ago: Option<u64>| {
            let input =
                |id: &&str| DiscoveredDevice::video("camera", id).with_physical_group_id("usb:5-1");
            let mut closed = Closed::new(ids.iter().map(input).collect());
            if let Some(ago) = ago {
                let at = Instant::now()
                    .checked_sub(Duration::from_millis(ago))
                    .unwrap();
                closed.at = Arc::new(OnceLock::from(at));
            }
            closed
        };
        let names = |stream: &Closed, preview: &Closed| {
            let cameras = stream.recent_with(preview).into_iter();
            cameras.map(|camera| camera.id).collect::<Vec<_>>()
        };
        for (stream, preview, name) in [(20, 10, "/dev/video4"), (10, 20, "/dev/video2")] {
            let stream = record(&["/dev/video2"], Some(stream));
            let preview = record(&["/dev/video4"], Some(preview));
            assert_eq!(names(&stream, &preview), [name], "the later name");
        }
        // The record of a Start that is still running is the later one.
        let start = record(&["/dev/video4"], None);
        let preview = record(&["/dev/video2"], Some(10));
        assert_eq!(names(&start, &preview), ["/dev/video4"]);
        // A USB device with two inputs, one of them previewed after the stream.
        let stream = record(&["/dev/video2", "/dev/video4"], Some(20));
        let both = ["/dev/video2", "/dev/video4"];
        assert_eq!(names(&stream, &preview), both);
    }

    /// The camera reset itself and got another number, and was opened under its old name after that.
    /// The record from before the reset does not make it a USB device with two inputs.
    #[test]
    fn a_camera_that_was_replugged_is_no_second_input() {
        let camera = |id: &str, inode| DiscoveredDevice {
            usb_attachment: Some(UsbAttachment {
                port: "5-1".into(),
                bus: 5,
                number: 9,
                inode,
            }),
            ..DiscoveredDevice::video("camera", id).with_physical_group_id("usb:5-1")
        };
        let before = [camera("/dev/video4", 2), camera("/dev/video2", 1)];
        let closed = Closed::since(vec![camera("/dev/video2", 2)], &before);
        let there = closed.recent().iter().filter(|own| {
            let unit = own.usb_attachment.as_ref();
            unit.is_some_and(|unit| unit.inode == 2)
        });
        let there: Vec<_> = there.map(|own| own.id.as_str()).collect();
        assert_eq!(there, ["/dev/video2"]);
    }
}
