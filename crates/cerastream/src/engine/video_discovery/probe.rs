//! Reuse the stock v4l2src's format-to-caps code without starting a stream.

use std::ffi::CStr;
use std::fs::OpenOptions;
use std::io;
use std::os::{
    fd::{AsFd, BorrowedFd},
    unix::fs::OpenOptionsExt,
};

use cerastream_core::sources::{
    any_degenerate, dv_timings::probe_dv_timings_fd, monitor::caps_to_entries, DiscoveredDevice,
    DvProbe,
};
use gst::prelude::*;
use gstreamer as gst;

use super::{workers::Entry, Attachment};

#[repr(C)]
struct QueryCap {
    driver: [u8; 16],
    card: [u8; 32],
    bus: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

const _: () = assert!(std::mem::size_of::<QueryCap>() == 104);

impl QueryCap {
    fn read(fd: i32) -> io::Result<Self> {
        let mut caps = Self {
            driver: [0; 16],
            card: [0; 32],
            bus: [0; 32],
            version: 0,
            capabilities: 0,
            device_caps: 0,
            reserved: [0; 3],
        };
        // SAFETY: VIDIOC_QUERYCAP writes exactly the kernel UAPI record, and
        // the source still owns its READY-state descriptor on this worker.
        if unsafe { libc::ioctl(fd, 0x8068_5600, &raw mut caps) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(caps)
    }

    fn video_source(&self) -> bool {
        const DEVICE_CAPS: u32 = 0x8000_0000;
        const CAPTURE: u32 = 0x0000_1001;
        const OUTPUT_OR_TOUCH: u32 = 0x1000_2002;
        let caps = if self.capabilities & DEVICE_CAPS != 0 {
            self.device_caps
        } else {
            self.capabilities
        };
        caps & CAPTURE != 0 && caps & OUTPUT_OR_TOUCH == 0
    }
}

pub(super) fn source(row: &DiscoveredDevice) -> Option<gst::Element> {
    gst::ElementFactory::make("v4l2src")
        .property("device", row.path.as_deref()?)
        .build()
        .ok()
}

pub(super) fn enumerate(
    row: DiscoveredDevice,
    src: &gst::Element,
    attachment: &Attachment,
    entry: &Entry<'_>,
) -> Option<DiscoveredDevice> {
    if !entry.may_open() {
        return None;
    }
    let result = query(row, src, attachment, entry);
    src.set_state(gst::State::Null).ok()?;
    let mut row = result?;
    cerastream_core::sources::physical_group::read_video_hardware_serial(&mut row);
    Some(row)
}

fn query(
    mut row: DiscoveredDevice,
    src: &gst::Element,
    attachment: &Attachment,
    entry: &Entry<'_>,
) -> Option<DiscoveredDevice> {
    if src.set_state(gst::State::Ready).is_err() {
        return None;
    }
    (|| {
        let fd = src.property::<i32>("device-fd");
        // A blocked GStreamer transition alone is not evidence of driver entry.
        if fd < 0
            || !attachment.saw_descriptor(std::fs::metadata(format!("/proc/self/fd/{fd}")))
            || !entry.begin()
        {
            return None;
        }
        let native = QueryCap::read(fd).ok()?;
        if !native.video_source() {
            return None;
        }
        let caps = src.static_pad("src")?.query_caps(None);
        if caps.is_empty() || caps.is_any() {
            return None;
        }
        let text = |field: &[u8]| {
            CStr::from_bytes_until_nul(field)
                .ok()
                .map(|value| value.to_string_lossy().into_owned())
        };
        if row.display_name.is_empty() {
            row.display_name = text(&native.card)?;
        }
        row.platform_hints.driver = text(&native.driver);
        row.platform_hints.bus = text(&native.bus);
        let mut row = row.with_caps_entries(caps_to_entries(&caps));
        if any_degenerate(&row.caps_entries) {
            // SAFETY: src owns this descriptor and stays READY until the query returns.
            row.dv_timings = Some(probe_dv_timings_fd(unsafe { BorrowedFd::borrow_raw(fd) }));
        } else {
            row.dv_timings = Some(DvProbe::Unsupported);
        }
        Some(row)
    })()
}

pub(super) fn timings(path: &str, attachment: &Attachment, entry: &Entry<'_>) -> Option<DvProbe> {
    if !entry.may_open() {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path);
    match file {
        Ok(file) if attachment.saw_descriptor(file.metadata()) => {
            entry.begin().then(|| probe_dv_timings_fd(file.as_fd()))
        }
        Ok(_) => None,
        Err(_) => Some(DvProbe::Unsupported),
    }
}
