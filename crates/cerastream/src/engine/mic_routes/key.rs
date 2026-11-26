use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{open, openat, Mode, OFlags};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn trusted_dir(dir: &File, owner: u32) -> bool {
    dir.metadata()
        .is_ok_and(|stat| stat.uid() == owner && stat.mode() & 0o022 == 0)
}

pub(super) fn service_key() -> Option<[u8; 32]> {
    let mut parent = File::from(open(Path::new("/"), DIRECTORY, Mode::empty()).ok()?);
    if !trusted_dir(&parent, 0) {
        return None;
    }
    for component in ["var", "lib"] {
        parent = File::from(openat(&parent, component, DIRECTORY, Mode::empty()).ok()?);
        if !trusted_dir(&parent, 0) {
            return None;
        }
    }
    load_key(&parent, rustix::process::geteuid().as_raw())
}

pub(super) fn load_key(parent: &File, owner: u32) -> Option<[u8; 32]> {
    let state = File::from(openat(parent, "cerastream", DIRECTORY, Mode::empty()).ok()?);
    if !trusted_dir(&state, owner) {
        return None;
    }
    let file = File::from(
        openat(
            &state,
            "mic-route-proof.key",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
        || metadata.len() != 32
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(33);
    file.take(33).read_to_end(&mut bytes).ok()?;
    let key: [u8; 32] = bytes.try_into().ok()?;
    (key != [0; 32]).then_some(key)
}
