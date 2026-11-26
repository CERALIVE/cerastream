use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use cerastream_core::sources::is_plausible_serial;
use gstreamer::glib::{compute_hmac_for_data, ChecksumType};

use super::{Attachment, Family, Qualification, Route};

const ENTRY_LIMIT: usize = 256;

#[derive(Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) participants: BTreeMap<PathBuf, Participant>,
    pub(super) routes: Vec<Route>,
}

#[derive(PartialEq, Eq)]
pub(super) struct Participant {
    pub(super) family: Family,
    revision: String,
    configuration: String,
    address: (u32, u32),
    pub(super) proof: Option<String>,
}

pub(super) fn seal(key: &[u8; 32], [vendor, product]: Family, report: &str) -> String {
    // A receiver reporting through a different qualified revision/interface/
    // PCM must still collide. Route and attachment never enter the proof.
    let input = format!("cerastream:mic-report:v1\0{vendor}\0{product}\0{report}");
    let digest = compute_hmac_for_data(ChecksumType::Sha256, key, input.as_bytes());
    format!("mic-report-v1:{digest}")
}

fn read_small(path: &Path) -> Option<String> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(16_385)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= 16_384).then_some(text)
}

fn attr(parent: &Path, name: &str) -> Option<String> {
    let value = read_small(&parent.join(name))?;
    Some(value.strip_suffix('\n').unwrap_or(&value).to_owned())
}

fn field<'a>(db: &'a str, prefix: &str) -> Option<&'a str> {
    let mut matches = db.lines().filter_map(|line| line.strip_prefix(prefix));
    let value = matches.next()?;
    matches.next().is_none().then_some(value)
}

pub(super) fn vetted_report<'a>(rule: &Qualification, raw: &str, db: &'a str) -> Option<&'a str> {
    let report = field(db, "E:ID_SERIAL_SHORT=")?;
    let suffix = report.strip_prefix(rule.prefix)?;
    (report == raw
        && report.len() == rule.length
        && report
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && is_plausible_serial(report)
        && is_plausible_serial(suffix)
        && !rule
            .stand_ins
            .iter()
            .any(|stand_in| report.eq_ignore_ascii_case(stand_in)))
    .then_some(report)
}

fn entries(dir: &Path) -> Option<Vec<fs::DirEntry>> {
    let entries = fs::read_dir(dir)
        .ok()?
        .take(ENTRY_LIMIT + 1)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (entries.len() <= ENTRY_LIMIT).then_some(entries)
}

fn usb_participants(
    root: &Path,
    rules: &[Qualification],
) -> Option<BTreeMap<PathBuf, Participant>> {
    let mut participants = BTreeMap::new();
    for entry in entries(&root.join("sys/bus/usb/devices"))? {
        let path = fs::canonicalize(entry.path()).ok()?;
        if !path.starts_with(root.join("sys/devices")) {
            return None;
        }
        let event = read_small(&path.join("uevent"))?;
        match field(&event, "DEVTYPE=") {
            Some("usb_device") => {}
            Some("usb_interface" | "usb_port") => continue,
            _ => return None,
        }
        let vendor = attr(&path, "idVendor")?;
        let product = attr(&path, "idProduct")?;
        let Some(rule) = rules
            .iter()
            .find(|rule| rule.family == [vendor.as_str(), product.as_str()])
        else {
            continue;
        };
        let participant = Participant {
            family: rule.family,
            revision: attr(&path, "bcdDevice")?,
            // An applicable but not-yet-configured receiver must not disappear.
            configuration: attr(&path, "bConfigurationValue")?,
            address: (
                attr(&path, "busnum")?.parse().ok()?,
                attr(&path, "devnum")?.parse().ok()?,
            ),
            proof: None,
        };
        match participants.entry(path) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(participant);
            }
            std::collections::btree_map::Entry::Occupied(slot) if slot.get() == &participant => {}
            std::collections::btree_map::Entry::Occupied(_) => return None,
        }
    }
    Some(participants)
}

fn control_report(root: &Path, card_path: &Path, card: u32) -> Option<(String, u64)> {
    let control = fs::canonicalize(root.join(format!("sys/class/sound/controlC{card}"))).ok()?;
    if control.parent()? != card_path {
        return None;
    }
    let device_number = attr(&control, "dev")?;
    let (major, minor) = device_number.split_once(':')?;
    major.parse::<u32>().ok()?;
    minor.parse::<u32>().ok()?;
    let db = read_small(&root.join(format!("run/udev/data/c{device_number}")))?;
    let generation = field(&db, "I:")?.parse().ok()?;
    (generation != 0).then_some((db, generation))
}

fn route_report<'a>(rule: &Qualification, serial: &str, db: &'a str) -> Option<&'a str> {
    let [vendor, product] = rule.family;
    if field(db, "E:ID_BUS=")? != "usb"
        || field(db, "E:ID_VENDOR_ID=")? != vendor
        || field(db, "E:ID_MODEL_ID=")? != product
        || field(db, "E:ID_USB_INTERFACE_NUM=")? != rule.interface
    {
        return None;
    }
    vetted_report(rule, serial, db)
}

fn pipewire_report(
    root: &Path,
    pcm: &CapturePcm,
    raw: &str,
) -> Option<super::pipewire::DeviceReport> {
    // The ALSA SPA device uses the udev sound-card row, not the control row.
    let db = read_small(&root.join(format!("run/udev/data/+sound:card{}", pcm.card)))?;
    if field(&db, "E:ID_BUS=")? != "usb" || field(&db, "E:ID_SERIAL_SHORT=")? != raw {
        return None;
    }
    let generation = field(&db, "I:")?.parse().ok()?;
    if generation == 0 {
        return None;
    }
    let device = pcm
        .card_path
        .strip_prefix(root.join("sys"))
        .ok()?
        .to_str()?;
    let sysfs = format!("/{device}");
    Some(super::pipewire::DeviceReport {
        sysfs,
        bus_path: field(&db, "E:ID_PATH=").map_or_else(|| format!("/sys/{device}"), str::to_owned),
        serial: field(&db, "E:ID_SERIAL=")?.to_owned(),
        generation,
    })
}

struct CapturePcm {
    card: u32,
    pcm: u32,
    id: String,
    card_path: PathBuf,
    iface: Option<PathBuf>,
}

fn capture_pcms(root: &Path) -> Option<Vec<CapturePcm>> {
    let sound = root.join("sys/class/sound");
    let mut pcms = Vec::new();
    for entry in entries(&sound)? {
        let name = entry.file_name();
        let Some((card, pcm)) = name
            .to_str()
            .and_then(|name| name.strip_prefix("pcmC"))
            .and_then(|name| name.strip_suffix('c'))
            .and_then(|name| name.split_once('D'))
        else {
            continue;
        };
        let card: u32 = card.parse().ok()?;
        let pcm: u32 = pcm.parse().ok()?;
        let card_path = fs::canonicalize(sound.join(format!("card{card}"))).ok()?;
        if !card_path.starts_with(root.join("sys/devices"))
            || fs::canonicalize(entry.path()).ok()?.parent()? != card_path
        {
            return None;
        }
        pcms.push(CapturePcm {
            card,
            pcm,
            id: attr(&card_path, "id")?,
            iface: match fs::canonicalize(card_path.join("device")) {
                Ok(iface) => Some(iface),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return None,
            },
            card_path,
        });
    }
    Some(pcms)
}

pub(super) fn snapshot(root: &Path, rules: &[Qualification], key: &[u8; 32]) -> Option<Snapshot> {
    let mut participants = usb_participants(root, rules)?;
    let pcms = capture_pcms(root)?;
    let mut attachments = BTreeMap::new();
    let mut controls = BTreeMap::new();
    for (usb, member) in &mut participants {
        let mut offered = Vec::new();
        let mut complete = true;
        let serial = attr(usb, "serial");
        for rule in rules.iter().filter(|rule| {
            rule.family == member.family
                && rule.revision == member.revision
                && rule.configuration == member.configuration
        }) {
            let mut found = false;
            for (pcm, iface) in pcms.iter().filter_map(|pcm| {
                let iface = pcm.iface.as_ref()?;
                (iface.parent() == Some(usb) && pcm.pcm == rule.pcm).then_some((pcm, iface))
            }) {
                if attr(iface, "bInterfaceNumber").as_deref() != Some(rule.interface) {
                    continue;
                }
                if fs::read_link(iface.join("driver"))
                    .ok()
                    .as_deref()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    != Some("snd-usb-audio")
                {
                    continue;
                }
                found = true;
                let control = controls
                    .entry((&pcm.card_path, pcm.card))
                    .or_insert_with(|| control_report(root, &pcm.card_path, pcm.card));
                if let Some((raw, generation)) = control.as_ref().and_then(|(db, generation)| {
                    route_report(rule, serial.as_deref()?, db).map(|raw| (raw, *generation))
                }) {
                    let proof = seal(key, member.family, raw);
                    if member
                        .proof
                        .as_ref()
                        .is_some_and(|previous| previous != &proof)
                    {
                        complete = false;
                    }
                    member.proof = Some(proof);
                    let pipewire = pipewire_report(root, pcm, raw);
                    offered.push((pcm.card, pcm.pcm, generation, pipewire));
                } else {
                    complete = false;
                }
            }
            complete &= found;
        }
        if !complete || offered.is_empty() {
            member.proof = None;
        } else {
            for (card, pcm, generation, pipewire) in offered {
                if attachments
                    .insert(
                        (card, pcm),
                        (
                            Attachment {
                                path: usb.clone(),
                                control_generation: generation,
                                usb_address: member.address,
                            },
                            pipewire,
                        ),
                    )
                    .is_some()
                {
                    return None;
                }
            }
        }
    }
    drop(controls);
    let mut routes = pcms
        .into_iter()
        .map(|pcm| {
            let (attachment, pipewire) = attachments.remove(&(pcm.card, pcm.pcm)).unzip();
            Route {
                card: pcm.card,
                pcm: pcm.pcm,
                id: pcm.id,
                attachment,
                pipewire: pipewire.flatten(),
            }
        })
        .collect::<Vec<_>>();
    routes.sort_by_key(|route| (route.card, route.pcm));
    Some(Snapshot {
        participants,
        routes,
    })
}
