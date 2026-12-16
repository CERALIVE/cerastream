//! A private use-case manager supplies the exact PCM to stock `alsasrc`.
//! The manager's prefix selects its private tree, not the global PCM namespace.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr::{self, NonNull};

use gst::prelude::*;
use gstreamer as gst;
use libloading::os::unix::Library;

use cerastream_core::graph::properties::{set_alsa_device, AlsaDevice};

const PROFILE: &str = "/usr/share/cerastream/mic-ucm";
const TOP: &str = include_str!("../../../../../packaging/mic-ucm/ucm.conf");
const CAPTURE: &str = include_str!("../../../../../packaging/mic-ucm/capture.conf");

// Validate the loaded manager's whole tree, not a named PCM in ambient config.
const TREE: &str = "\
pcm.cerastream_verified {\n\
\t@args {\n\
\t\t0 CARD\n\
\t\t1 DEV\n\
\t\t2 SUBDEV\n\
\t\tCARD.type integer\n\
\t\tDEV.type integer\n\
\t\tSUBDEV.type integer\n\
\t}\n\
\ttype hw\n\
\tcard $CARD\n\
\tdevice $DEV\n\
\tsubdevice $SUBDEV\n\
}\n";

pub(super) fn service_profile() -> bool {
    let root = Path::new(PROFILE);
    std::env::var_os("ALSA_CONFIG_UCM2").as_deref() == Some(root.as_os_str())
        && root.ancestors().all(|path| trusted(path, true))
        && profile_files(root)
        && ["ucm.conf", "capture.conf"]
            .iter()
            .all(|name| trusted(&root.join(name), false))
}

pub(super) fn service_supported() -> bool {
    if !service_profile() {
        return false;
    }
    // Load the same plugin/SONAME the graph will use, without changing its state.
    let Ok(_source) = gst::ElementFactory::make("alsasrc").build() else {
        return false;
    };
    Manager::open()
        .and_then(|manager| manager.device(0, 0))
        .is_some()
}

fn profile_files(root: &Path) -> bool {
    [("ucm.conf", TOP), ("capture.conf", CAPTURE)]
        .iter()
        .all(|(path, expected)| {
            let path = root.join(path);
            fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_file() && Some(m.len()) == u64::try_from(expected.len()).ok())
                && fs::read_to_string(path).is_ok_and(|bytes| bytes == *expected)
        })
}

fn trusted(path: &Path, directory: bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        m.uid() == 0 && m.mode() & 0o022 == 0 && if directory { m.is_dir() } else { m.is_file() }
    })
}

type UcmOpen = unsafe extern "C" fn(*mut *mut c_void, *const c_char) -> c_int;
type UcmClose = unsafe extern "C" fn(*mut c_void) -> c_int;
type UcmGet = unsafe extern "C" fn(*mut c_void, *const c_char, *mut *const c_char) -> c_int;

struct Manager {
    library: Library,
    pointer: NonNull<c_void>,
    close: UcmClose,
}

// SAFETY (Send): The manager is moved, never shared or used after attachment.
// ALSA holds its registry mutex when opening by prefix or unregistering it.
unsafe impl Send for Manager {}

impl Manager {
    fn open() -> Option<Self> {
        // SAFETY (FFI): Reuse the exact already-loaded ALSA SONAME, with its
        // documented public UCM ABI. No alternate library is loaded.
        let library =
            unsafe { Library::open(Some("libasound.so.2"), libc::RTLD_NOLOAD | libc::RTLD_NOW) }
                .ok()?;
        // SAFETY (FFI): These symbol signatures are the public use-case.h ABI.
        let (open, close) = unsafe {
            (
                *library.get::<UcmOpen>(b"snd_use_case_mgr_open\0").ok()?,
                *library.get::<UcmClose>(b"snd_use_case_mgr_close\0").ok()?,
            )
        };
        let mut pointer = ptr::null_mut();
        // SAFETY (FFI): The output slot is writable and the name is NUL-terminated.
        if unsafe { open(&mut pointer, c"strict:cerastream-verified".as_ptr()) } != 0 {
            return None;
        }
        Some(Self {
            library,
            pointer: NonNull::new(pointer)?,
            close,
        })
    }

    fn get(&self, key: &CStr) -> Option<String> {
        // SAFETY (FFI): This symbol signature is the public use-case.h ABI.
        let get = unsafe { self.library.get::<UcmGet>(b"snd_use_case_get\0") }.ok()?;
        let mut value = ptr::null();
        // SAFETY (FFI): The live manager borrows the key and writes to the local output slot.
        if unsafe { get(self.pointer.as_ptr(), key.as_ptr(), &mut value) } != 0 || value.is_null() {
            return None;
        }
        // SAFETY (FFI): A successful UCM get returns a caller-owned NUL-terminated allocation.
        let text = unsafe {
            let text = CStr::from_ptr(value).to_str().ok().map(str::to_owned);
            libc::free(value.cast_mut().cast());
            text
        };
        text
    }

    fn device(&self, card: u32, pcm: u32) -> Option<String> {
        if self.get(c"_alibcfg")?.as_str() != TREE {
            return None;
        }
        let prefix = self.get(c"_alibpref")?;
        let hex = prefix.strip_prefix("_ucm")?.strip_suffix('.')?;
        if hex.len() != 4 || !hex.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return None;
        }
        let card = i32::try_from(card).ok()?;
        let pcm = i32::try_from(pcm).ok()?;
        Some(format!(
            "{prefix}cerastream_verified:CARD={card},DEV={pcm},SUBDEV=0"
        ))
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        // SAFETY (FFI, invalid free): Clear this single owner's registered
        // manager exactly once, before releasing the library that owns it.
        let status = unsafe { (self.close)(self.pointer.as_ptr()) };
        debug_assert_eq!(status, 0);
    }
}

pub(super) fn configure(source: &gst::Element, card: u32, pcm: u32) -> Option<()> {
    if !service_profile() {
        return None;
    }
    let manager = Manager::open()?;
    let device = manager.device(card, pcm)?;
    set_alsa_device(source, AlsaDevice::PrivateUcm(&device)).ok()?;
    // Keep the private configuration live for this element's open and close.
    source.add_weak_ref_notify(move || drop(manager));
    Some(())
}

#[cfg(test)]
#[path = "../tests/mic_alsa_profile.rs"]
mod tests;
