use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use cerastream_core::sources::dv_timings::{probe_dv_timings, DvProbe};
use cerastream_ipc::error::CaptureCause;

use super::{Colorimetry, CurrentFormat};

// v4l2_format's union includes a pointer; preserve its native alignment without
// reading a Rust union or creating references to packed v4l2_pix_format_mplane.
#[repr(C)]
struct FormatPayload {
    alignment: [usize; 0],
    bytes: [u8; 200],
}

#[repr(C)]
struct Format {
    kind: u32,
    payload: FormatPayload,
}

const fn request(direction: libc::c_ulong, size: usize, number: libc::c_ulong) -> libc::c_ulong {
    (direction << 30) | ((size as libc::c_ulong) << 16) | (0x56 << 8) | number
}

pub(crate) fn probe(path: &str) -> Result<CurrentFormat, CaptureCause> {
    let mode = match probe_dv_timings(path) {
        DvProbe::Locked(mode) => mode,
        DvProbe::NoSignal => return Err(CaptureCause::NoSignal),
        DvProbe::Unsupported => return Err(CaptureCause::NegotiationFailed),
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| classify_io(&error))?;
    let raw = get_format(&file, 9)
        .or_else(|error| match error.raw_os_error() {
            Some(libc::EINVAL | libc::ENOTTY) => get_format(&file, 1),
            _ => Err(error),
        })
        .map_err(|error| classify_io(&error))?;
    let current = decode_format(raw.kind, &raw.payload.bytes, mode.framerate)?;
    if current.width != mode.width || current.height != mode.height {
        return Err(CaptureCause::NegotiationFailed);
    }
    Ok(current)
}

fn get_format(file: &File, kind: u32) -> std::io::Result<Format> {
    let mut format = Format {
        kind,
        payload: FormatPayload {
            alignment: [],
            bytes: [0; 200],
        },
    };
    // SAFETY: [Category 8 — FFI] the native-aligned, initialized v4l2_format
    // buffer has the ioctl's exact size; file owns the fd and the kernel retains
    // no pointer after this synchronous G_FMT. Only integer bytes are decoded.
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            request(3, size_of::<Format>(), 4),
            &mut format,
        )
    };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(format)
    }
}

pub(crate) fn decode_format(
    kind: u32,
    bytes: &[u8; 200],
    framerate: String,
) -> Result<CurrentFormat, CaptureCause> {
    let word = |offset| {
        u32::from_ne_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ])
    };
    let colorimetry = match kind {
        9 => Colorimetry {
            colorspace: word(16),
            ycbcr_enc: u32::from(bytes[182]),
            quantization: u32::from(bytes[183]),
            xfer_func: u32::from(bytes[184]),
        },
        1 => Colorimetry {
            colorspace: word(24),
            ycbcr_enc: word(36),
            quantization: word(40),
            xfer_func: word(44),
        },
        _ => return Err(CaptureCause::NegotiationFailed),
    };
    Ok(CurrentFormat {
        width: word(0),
        height: word(4),
        fourcc: word(8).to_le_bytes(),
        field: word(12),
        framerate,
        colorimetry,
    })
}

fn classify_io(error: &std::io::Error) -> CaptureCause {
    match error.raw_os_error() {
        Some(libc::EBUSY) => CaptureCause::DeviceBusy,
        Some(libc::ENOLINK | libc::ENOLCK) => CaptureCause::NoSignal,
        _ => CaptureCause::NegotiationFailed,
    }
}

#[repr(C)]
struct Subscription {
    kind: u32,
    id: u32,
    flags: u32,
    reserved: [u32; 5],
}

#[repr(C)]
struct Event {
    kind: u32,
    payload: [u64; 8],
    pending: u32,
    sequence: u32,
    timestamp: libc::timespec,
    id: u32,
    reserved: [u32; 8],
}

pub(crate) enum SourceChanges {
    Kernel(File),
    #[cfg(test)]
    Mock(std::sync::atomic::AtomicBool),
}

impl SourceChanges {
    pub(crate) fn subscribe(path: &str) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let mut subscription = Subscription {
            kind: 5,
            id: 0,
            flags: 0,
            reserved: [0; 5],
        };
        // SAFETY: [Category 8 — FFI] exact initialized v4l2_event_subscription
        // layout, exclusive borrow for the call, fd owned by file, no retained pointer.
        let result = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                request(1, size_of::<Subscription>(), 90),
                &mut subscription,
            )
        };
        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(Self::Kernel(file))
        }
    }

    pub(crate) fn take_changed(&self) -> std::io::Result<bool> {
        let file = match self {
            Self::Kernel(file) => file,
            #[cfg(test)]
            Self::Mock(pending) => {
                return Ok(pending.swap(false, std::sync::atomic::Ordering::SeqCst))
            }
        };
        let mut changed = false;
        for _ in 0..32 {
            let mut event = Event {
                kind: 0,
                payload: [0; 8],
                pending: 0,
                sequence: 0,
                timestamp: libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
                id: 0,
                reserved: [0; 8],
            };
            // SAFETY: [Category 8 — FFI] exact initialized native v4l2_event
            // layout and ioctl size; O_NONBLOCK bounds the call, self owns its fd.
            let result = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    request(2, size_of::<Event>(), 89),
                    &mut event,
                )
            };
            if result < 0 {
                let error = std::io::Error::last_os_error();
                return if error.kind() == std::io::ErrorKind::WouldBlock {
                    Ok(changed)
                } else {
                    Err(error)
                };
            }
            changed |= event.kind == 5;
            if event.pending == 0 {
                break;
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4l2_native_layout_matches_linux_uapi() {
        assert_eq!(size_of::<Subscription>(), 32);
        assert_eq!(std::mem::offset_of!(Format, payload), align_of::<usize>());
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<Format>(), 208);
            assert_eq!(size_of::<Event>(), 136);
            assert_eq!(std::mem::offset_of!(Event, timestamp), 80);
            assert_eq!(request(3, size_of::<Format>(), 4), 0xc0d05604);
        }
    }

    #[test]
    fn single_planar_format_decodes_all_four_color_fields() {
        let mut bytes = [0; 200];
        for (offset, value) in [
            (0, 720u32),
            (4, 576),
            (8, u32::from_le_bytes(*b"BGR3")),
            (12, 1),
            (24, 6),
            (36, 1),
            (40, 1),
            (44, 2),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
        }
        let current = decode_format(1, &bytes, "25/1".into()).unwrap();
        assert_eq!(
            (current.width, current.height, current.fourcc),
            (720, 576, *b"BGR3")
        );
        assert_eq!(
            current.colorimetry,
            Colorimetry {
                colorspace: 6,
                ycbcr_enc: 1,
                quantization: 1,
                xfer_func: 2
            }
        );
    }

    #[test]
    fn source_change_mock_drains_once_like_the_nonblocking_kernel_queue() {
        let watch = SourceChanges::Mock(std::sync::atomic::AtomicBool::new(true));
        assert!(watch.take_changed().unwrap());
        assert!(!watch.take_changed().unwrap());
    }
}
