//! Snapshot udev's V4L2 metadata without touching a character device.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use cerastream_core::sources::{
    physical_group::attach_physical_identity, DeviceKind, DiscoveredDevice, PlatformHints,
};

#[derive(Clone)]
pub(super) struct Node {
    pub row: DiscoveredDevice,
    pub capture: bool,
    pub attachment: Attachment,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Attachment {
    syspath: PathBuf,
    inode: u64,
    device: u64,
}

impl Attachment {
    pub(super) fn still_present(&self, path: &str) -> bool {
        fs::metadata(path).is_ok_and(|stat| self.same_node(&stat))
    }

    pub(super) fn saw_descriptor(&self, result: io::Result<fs::Metadata>) -> bool {
        result.is_ok_and(|stat| stat.file_type().is_char_device() && self.same_node(&stat))
    }

    fn same_node(&self, stat: &fs::Metadata) -> bool {
        stat.ino() == self.inode && stat.rdev() == self.device
    }
}

#[cfg(test)]
impl Attachment {
    pub(super) fn fixture_present(path: &str) -> Self {
        let stat = fs::metadata(path).unwrap();
        Self {
            syspath: path.into(),
            inode: stat.ino(),
            device: stat.rdev(),
        }
    }

    pub(super) fn fixture(path: &str) -> Self {
        Self {
            syspath: path.into(),
            inode: 0,
            device: 0,
        }
    }
}

pub(super) fn enumerate() -> io::Result<BTreeMap<String, Node>> {
    let entries = match fs::read_dir("/sys/class/video4linux") {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    Ok(entries
        .filter_map(Result::ok)
        .filter_map(|entry| read_node(&entry.path()))
        .map(|node| (node.row.id.clone(), node))
        .collect())
}

fn read_node(sysfs: &Path) -> Option<Node> {
    let syspath = sysfs.canonicalize().ok()?;
    let devnum = fs::read_to_string(syspath.join("dev")).ok()?;
    let (major, minor) = devnum.trim().split_once(':')?;
    let device = libc::makedev(major.parse().ok()?, minor.parse().ok()?);
    let db =
        fs::read_to_string(Path::new("/run/udev/data").join(format!("c{}", devnum.trim()))).ok()?;
    let props: BTreeMap<_, _> = db
        .lines()
        .filter_map(|line| line.strip_prefix("E:")?.split_once('='))
        .collect();
    if props.get("ID_V4L_VERSION") != Some(&"2") {
        return None;
    }
    let path = Path::new("/dev").join(sysfs.file_name()?);
    let stat = path.metadata().ok()?;
    if !stat.file_type().is_char_device() || stat.rdev() != device {
        return None;
    }
    let mut row = from_properties(path.to_str()?, &props);
    row.platform_hints.driver = syspath
        .join("device/driver")
        .canonicalize()
        .ok()
        .and_then(|driver| driver.file_name()?.to_str().map(str::to_owned));
    // UVC's QUERYCAP bus_info uses "usb-" + the host controller's device name
    // + the USB devpath. Reproduce it for serial-less admission before open.
    row.platform_hints.bus = usb_bus_info(&syspath);
    Some(Node {
        row: attach_physical_identity(row),
        capture: props
            .get("ID_V4L_CAPABILITIES")
            .is_some_and(|v| v.contains(":capture:")),
        attachment: Attachment {
            syspath,
            inode: stat.ino(),
            device,
        },
    })
}

fn from_properties(path: &str, props: &BTreeMap<&str, &str>) -> DiscoveredDevice {
    let property = |key| props.get(key).copied().filter(|value| !value.is_empty());
    let display = [
        "ID_V4L_PRODUCT",
        "ID_MODEL_FROM_DATABASE",
        "ID_MODEL_ENC",
        "ID_MODEL",
    ]
    .into_iter()
    .find_map(property)
    .unwrap_or_default();
    DiscoveredDevice::new(
        DeviceKind::Video,
        display,
        Some(path.to_owned()),
        property("ID_SERIAL").map(str::to_owned),
    )
    .with_hints(PlatformHints {
        api: Some("v4l2".into()),
        vendor_id: property("ID_VENDOR_ID").map(str::to_owned),
        product_id: property("ID_MODEL_ID").map(str::to_owned),
        ..PlatformHints::default()
    })
}

fn usb_bus_info(syspath: &Path) -> Option<String> {
    let device = syspath.ancestors().find(|p| p.join("idVendor").is_file())?;
    let devpath = fs::read_to_string(device.join("devpath")).ok()?;
    let hub = device.ancestors().find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("usb"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })?;
    let controller = hub.parent()?.file_name()?.to_str()?;
    Some(format!("usb-{controller}-{}", devpath.trim()))
}
