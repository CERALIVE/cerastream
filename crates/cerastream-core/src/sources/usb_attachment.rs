//! Internal USB identity. Independent of interface state and public device IDs.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::physical_group::{usb_device_dir_under_root, usb_group_key};
use super::uvc_selector::usb_port_dir;
use super::DiscoveredDevice;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsbAttachment {
    pub port: String,
    pub bus: u8,
    pub number: u8,
    pub inode: u64,
}

impl UsbAttachment {
    #[must_use]
    pub fn for_node(root: &Path, row: &DiscoveredDevice) -> Option<Self> {
        Self::read(&usb_device_dir_under_root(root, row)?)
    }

    #[must_use]
    pub fn at_port(root: &Path, port: &str) -> Option<Self> {
        Self::read(&usb_port_dir(root, port)?)
    }

    pub(super) fn read(dir: &Path) -> Option<Self> {
        let port = usb_group_key(dir)?;
        let (port_bus, chain) = port.strip_prefix("usb:")?.split_once('-')?;
        let bus = number(dir, "busnum")?;
        let dev = number(dir, "devnum")?;
        if port_bus.parse::<u8>().ok()? != bus
            || bus == 0
            || !(1..=127).contains(&dev)
            || !chain
                .split('.')
                .all(|step| step.parse::<u8>().is_ok_and(|step| step > 0))
        {
            return None;
        }
        Some(Self {
            port,
            bus,
            number: dev,
            inode: dir.metadata().ok()?.ino(),
        })
    }

    #[must_use]
    pub fn selector(&self) -> String {
        format!("bus:{}:{}", self.bus, self.number)
    }

    /// Whether this attachment still stands at its port: the same device object,
    /// at the same address. A re-enumerated, replaced or removed unit does not.
    #[must_use]
    pub fn stands(&self, root: &Path) -> bool {
        Self::at_port(root, &self.port).as_ref() == Some(self)
    }

    /// Whether its port is proven empty or has another device object. A failed read proves
    /// neither, and then [`Self::stands`] is false too.
    #[must_use]
    pub fn gone(&self, root: &Path) -> bool {
        let port = self.port.trim_start_matches("usb:");
        match root.join("sys/bus/usb/devices").join(port).metadata() {
            Ok(unit) => unit.ino() != self.inode,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    }
}

fn number(dir: &Path, key: &str) -> Option<u8> {
    std::fs::read_to_string(dir.join(key))
        .ok()?
        .trim()
        .parse()
        .ok()
}
