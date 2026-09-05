//! The HDMI-RX EDID hardware-write boundary: one injectable trait, one real
//! `VIDIOC_S_EDID`/`VIDIOC_G_EDID` implementation, and the per-profile blobs.
//!
//! Same shape as `sources::dv_timings`: the ioctl is a thin `libc`-only leaf and
//! everything that DECIDES anything lives above it, behind [`EdidWriter`], so
//! the whole transaction is testable with no capture hardware.

use cerastream_ipc::messages::EdidProfile;

/// One EDID block. Both profiles are two blocks (base + CEA extension), the
/// shape `VIDIOC_S_EDID` takes on `rk_hdmirx`.
pub(crate) const EDID_BLOCK_BYTES: usize = 128;

/// Blocks per profile — base + one CEA-861 extension.
pub(crate) const EDID_BLOCKS: usize = 2;

/// What a `VIDIOC_S_EDID` / `VIDIOC_G_EDID` attempt answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EdidError {
    /// The driver refused because its own vb2 queue is streaming (`-EBUSY`).
    ///
    /// This is the kernel's belt-and-braces guard behind the engine's own
    /// capture-liveness pre-check, and it maps to the SAME typed `capture-active`
    /// refusal — a raw errno must never reach an RPC caller.
    Busy,
    /// Any other failure: the node would not open, the ioctl was rejected, or
    /// the read-back returned a short buffer. Carries operator-readable detail.
    Io(String),
}

/// The hardware-write seam. Production is [`V4l2EdidWriter`]; tests substitute a
/// fake so no test ever opens a real `/dev/video*` node.
pub(crate) trait EdidWriter: Send + Sync {
    fn write(&self, profile: EdidProfile) -> Result<(), EdidError>;
    fn read_back(&self) -> Result<Vec<u8>, EdidError>;
}

/// The bytes a profile writes.
///
/// **Placeholder content.** The real per-profile EDID blobs are authored in the
/// kernel-patch repository that owns the receiver's mode advertisement; this
/// engine only needs a byte sequence that is (a) deterministic, (b) distinct per
/// profile, and (c) structurally an EDID, so the write→read-back→compare branch
/// is exercised end to end. Swapping in the real blobs changes this function and
/// nothing else.
pub(crate) fn profile_blob(profile: EdidProfile) -> Vec<u8> {
    let tag = match profile {
        EdidProfile::Full => 0xF0_u8,
        EdidProfile::Robust4k60 => 0x4B,
    };
    let mut blob = vec![0_u8; EDID_BLOCK_BYTES * EDID_BLOCKS];
    // The fixed 8-byte EDID 1.x header, so the placeholder is at least the
    // shape a driver would accept rather than an arbitrary run of bytes.
    blob[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    blob[8] = tag;
    for (index, byte) in blob.iter_mut().enumerate().skip(9) {
        *byte = tag ^ (index as u8);
    }
    for block in 0..EDID_BLOCKS {
        let start = block * EDID_BLOCK_BYTES;
        let end = start + EDID_BLOCK_BYTES - 1;
        // EDID's per-block checksum: the 128 bytes must sum to 0 mod 256.
        let sum = blob[start..end]
            .iter()
            .fold(0_u8, |acc, byte| acc.wrapping_add(*byte));
        blob[end] = 0_u8.wrapping_sub(sum);
    }
    blob
}

/// The real receiver, driven through `VIDIOC_S_EDID` / `VIDIOC_G_EDID`.
pub(crate) struct V4l2EdidWriter {
    device_path: String,
}

impl V4l2EdidWriter {
    pub(crate) fn new(device_path: impl Into<String>) -> Self {
        Self {
            device_path: device_path.into(),
        }
    }
}

impl EdidWriter for V4l2EdidWriter {
    fn write(&self, profile: EdidProfile) -> Result<(), EdidError> {
        ioctl::set_edid(&self.device_path, &profile_blob(profile))
    }

    fn read_back(&self) -> Result<Vec<u8>, EdidError> {
        ioctl::get_edid(&self.device_path, EDID_BLOCKS)
    }
}

#[cfg(target_os = "linux")]
mod ioctl {
    //! `VIDIOC_S_EDID` / `VIDIOC_G_EDID` against a v4l2 node.
    //!
    //! `libc` only, matching `sources::dv_timings`, so this still cross-compiles
    //! to the aarch64 device image without a v4l2 wrapper crate.

    use std::ffi::CString;

    use super::{EdidError, EDID_BLOCK_BYTES};

    /// `struct v4l2_edid`. NOT packed (unlike `v4l2_dv_timings`), so the pointer
    /// keeps its natural alignment and the size the kernel checks against
    /// `_IOC_SIZE` is the ordinary `size_of`.
    #[repr(C)]
    struct V4l2Edid {
        pad: u32,
        start_block: u32,
        blocks: u32,
        reserved: [u32; 5],
        edid: *mut u8,
    }

    /// Linux `_IOC` encoding: `(dir << 30) | (size << 16) | (type << 8) | nr`,
    /// with `dir = _IOC_READ | _IOC_WRITE = 3` for both `_IOWR` calls. The size
    /// is derived rather than literal so a 32-bit target stays correct.
    const fn iowr(nr: libc::c_ulong) -> libc::c_ulong {
        (3 << 30) | ((std::mem::size_of::<V4l2Edid>() as libc::c_ulong) << 16) | (0x56 << 8) | nr
    }

    const VIDIOC_G_EDID: libc::c_ulong = iowr(40);
    const VIDIOC_S_EDID: libc::c_ulong = iowr(41);

    struct Fd(libc::c_int);

    impl Drop for Fd {
        fn drop(&mut self) {
            unsafe { libc::close(self.0) };
        }
    }

    fn open(device_path: &str) -> Result<Fd, EdidError> {
        let path = CString::new(device_path)
            .map_err(|_| EdidError::Io(format!("device path {device_path:?} is not a C string")))?;
        // Read-write: `VIDIOC_S_EDID` mutates driver state, so O_RDONLY is
        // refused. Non-blocking so a receiver mid-signal-change cannot wedge the
        // RPC that opened it.
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(EdidError::Io(format!("cannot open {device_path}: {err}")));
        }
        Ok(Fd(fd))
    }

    fn classify(err: &std::io::Error, what: &str, device_path: &str) -> EdidError {
        match err.raw_os_error() {
            Some(libc::EBUSY) => EdidError::Busy,
            _ => EdidError::Io(format!("{what} on {device_path} failed: {err}")),
        }
    }

    pub(super) fn set_edid(device_path: &str, blob: &[u8]) -> Result<(), EdidError> {
        let fd = open(device_path)?;
        let mut bytes = blob.to_vec();
        let mut request = V4l2Edid {
            pad: 0,
            start_block: 0,
            blocks: (bytes.len() / EDID_BLOCK_BYTES) as u32,
            reserved: [0; 5],
            edid: bytes.as_mut_ptr(),
        };
        let rc = unsafe { libc::ioctl(fd.0, VIDIOC_S_EDID, std::ptr::from_mut(&mut request)) };
        if rc < 0 {
            return Err(classify(
                &std::io::Error::last_os_error(),
                "VIDIOC_S_EDID",
                device_path,
            ));
        }
        Ok(())
    }

    pub(super) fn get_edid(device_path: &str, blocks: usize) -> Result<Vec<u8>, EdidError> {
        let fd = open(device_path)?;
        let mut bytes = vec![0_u8; blocks * EDID_BLOCK_BYTES];
        let mut request = V4l2Edid {
            pad: 0,
            start_block: 0,
            blocks: blocks as u32,
            reserved: [0; 5],
            edid: bytes.as_mut_ptr(),
        };
        let rc = unsafe { libc::ioctl(fd.0, VIDIOC_G_EDID, std::ptr::from_mut(&mut request)) };
        if rc < 0 {
            return Err(classify(
                &std::io::Error::last_os_error(),
                "VIDIOC_G_EDID",
                device_path,
            ));
        }
        let returned = request.blocks as usize * EDID_BLOCK_BYTES;
        if returned < bytes.len() {
            return Err(EdidError::Io(format!(
                "VIDIOC_G_EDID on {device_path} returned {returned} bytes, expected {}",
                bytes.len()
            )));
        }
        Ok(bytes)
    }
}

#[cfg(not(target_os = "linux"))]
mod ioctl {
    use super::EdidError;

    fn unsupported(device_path: &str) -> EdidError {
        EdidError::Io(format!(
            "EDID profiles need a Linux v4l2 node; {device_path} is unreachable on this host"
        ))
    }

    pub(super) fn set_edid(device_path: &str, _blob: &[u8]) -> Result<(), EdidError> {
        Err(unsupported(device_path))
    }

    pub(super) fn get_edid(device_path: &str, _blocks: usize) -> Result<Vec<u8>, EdidError> {
        Err(unsupported(device_path))
    }
}
