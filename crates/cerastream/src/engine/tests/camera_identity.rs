//! A normal Start opens its camera twice with one selector: the probe, then the live leg
//! once the transport has connected and the program goes to PLAYING. A rejoin does
//! the same. `libuvch264src` matches `serial:` by first match over libusb's
//! enumeration, so another unit with the same serial, plugged in between and
//! listed first, could take the live open while the status names the probed one.

use std::path::{Path, PathBuf};

use super::passthrough_start::uvc_start;
use super::recorded_camera::{keep_sizes, record, replaying, Recording, TICK};
use super::*;
use cerastream_core::sources::usb_attachment::UsbAttachment;
use cerastream_ipc::error::{CaptureCause, CaptureCauseEntry};
use cerastream_ipc::events::TransitionKind;
use gstreamer::glib;
use gstreamer::subclass::prelude::*;

use crate::engine::bitrate_bounds::BitrateBounds;
use crate::engine::capture::resolve::SYSFS_ROOT;
use crate::engine::capture_rebind::bus_error::{capture_leg_element_name, CaptureErrorRouter};
use crate::engine::capture_resilience::recovery_lanes::{RecoveryLane, REPROMOTE_DWELL_MS};
use crate::engine::capture_resilience::{plan_rejoins, ActiveIntent, Rejoin, StartOrigin};
use crate::engine::mic_routes::tests::Fixture;
use crate::engine::platform_plan::PlatformPlan;
use crate::engine::preview_publish::build_idle_preview_pipeline;
use crate::engine::stream_cameras::StreamCameras;
use crate::engine::STANDBY_LEG_ID;

#[path = "camera_walk.rs"]
pub(super) mod camera_walk;
#[path = "change_presence.rs"]
mod change_presence;
#[path = "closed_camera.rs"]
mod closed_camera;
#[path = "compressed_inset.rs"]
mod compressed_inset;
#[path = "lost_together.rs"]
mod lost_together;
#[path = "mjpeg_activation.rs"]
mod mjpeg_activation;
#[path = "number_reuse.rs"]
mod number_reuse;
#[path = "number_taken.rs"]
pub(super) mod number_taken;
#[path = "preview_handoff.rs"]
mod preview_handoff;
#[path = "rejoin_presence.rs"]
mod rejoin_presence;
#[path = "replug_start.rs"]
mod replug_start;
#[path = "rollback_loss.rs"]
mod rollback_loss;
#[path = "silent_resize.rs"]
mod silent_resize;
#[path = "unplug_during_change.rs"]
pub(super) mod unplug_during_change;

/// The serial both units report: plausible, and unique until the twin arrives.
pub(super) const SERIAL: &str = "A1B2C3D4E5";
pub(super) const A: &str = "/dev/video2";
const C: &str = "/dev/video3";

type Hook = Box<dyn FnOnce() + Send>;

/// One unit as libusb enumerates it, apart from the synthetic sysfs: a test can
/// take the kernel's proof away without the bus noticing, or the reverse.
struct Unit {
    port: &'static str,
    busnum: &'static str,
    devnum: &'static str,
    serial: &'static str,
}

#[derive(Default)]
struct Bus {
    root: PathBuf,
    /// Units in libusb's enumeration order.
    units: Vec<Unit>,
    /// Each `libuvch264src` start: its selector and the port it opened.
    opens: Vec<(Option<String>, Option<&'static str>)>,
    /// Each open (by index) that has not ended, and the unit it has: its port and address.
    held: Vec<(usize, &'static str, &'static str)>,
    /// The port of a unit with two camera inputs, each of which opens once.
    two_inputs: Option<&'static str>,
    built: usize,
    on_open: Option<Hook>,
    last_open: glib::WeakRef<FirstMatchCamera>,
    fault: Option<replug_start::Fault>,
    /// Cameras open on the way to READY, as those of V4L2 do, so one that is gone fails there.
    opens_in_ready: bool,
    /// The only sizes of the camera on A's port, which refuses every other one.
    sizes_of_a: Option<&'static [(u32, u32)]>,
    /// Runs once, when the camera of this open (by index) closes.
    on_close: Option<(usize, Hook)>,
    /// Runs once, when this camera element (by index) is built: after the last
    /// check a leg's probe makes, before that element is activated.
    on_build: Option<(usize, Hook)>,
    /// Runs once, when this camera element (by count) leaves NULL. The program's do so
    /// after the last check, before any of them opens its camera.
    on_ready: Option<(usize, Hook)>,
    ready: usize,
    /// Runs once, when the transport connects: legs built, not yet opened.
    on_connect: Option<Hook>,
    fail_next_connect: bool,
    transport_stops: usize,
    first_payload: Option<tokio::sync::oneshot::Sender<usize>>,
    silence_next_decoder: bool,
    /// The next decoder's stream ends at once, with no picture and no error.
    end_next_decoder: bool,
    /// The pacing floor the transport was last given, kbps.
    paced: Option<u32>,
}

static BUS: parking_lot::Mutex<Option<Bus>> = parking_lot::Mutex::new(None);

impl Bus {
    /// The port `selector` names, as `libuvch264src` matches it: an ordinal, `vid:pid`
    /// and `serial:` take the first match in enumeration order, `bus:` only that
    /// address (gstlibuvcsrc `tests/test_device_select.c`).
    fn port(&self, selector: Option<&str>) -> Option<&'static str> {
        let first = |matches: &dyn Fn(&Unit) -> bool| {
            self.units
                .iter()
                .find(|unit| matches(unit))
                .map(|unit| unit.port)
        };
        match selector {
            None => first(&|_| true),
            Some(ordinal) if ordinal.bytes().all(|b| b.is_ascii_digit()) => ordinal
                .parse::<usize>()
                .ok()
                .and_then(|n| self.units.get(n))
                .map(|unit| unit.port),
            Some(selector) => match selector.split_once(':') {
                Some(("serial", serial)) => first(&|unit| unit.serial == serial),
                Some(("bus", address)) => {
                    first(&|unit| address == format!("{}:{}", unit.busnum, unit.devnum))
                }
                Some((vid, pid)) => first(&|_| (vid, pid) == ("2ca3", "0023")),
                None => None,
            },
        }
    }
}

/// The port `selector` opens. The last answer is whether the unit can be had: libuvc claims
/// the interface of an input, so that opens once.
fn open(selector: Option<&str>) -> (usize, Option<&'static str>, bool) {
    let mut bus = BUS.lock();
    let bus = bus.as_mut().expect("a bus is set up");
    let opened = bus.port(selector);
    bus.opens.push((selector.map(str::to_owned), opened));
    let open = bus.opens.len() - 1;
    let unit = bus.units.iter().find(|unit| Some(unit.port) == opened);
    let Some((port, devnum)) = unit.map(|unit| (unit.port, unit.devnum)) else {
        return (open, None, false);
    };
    let held = bus.held.iter();
    let held = held.filter(|(_, own, address)| (*own, *address) == (port, devnum));
    let free = held.count() <= usize::from(bus.two_inputs == Some(port));
    if free {
        bus.held.push((open, port, devnum));
    }
    (open, opened, free)
}

/// The unit at `port` has a second camera input, with a node of its own.
pub(super) fn has_two_inputs(port: &'static str) {
    BUS.lock().as_mut().unwrap().two_inputs = Some(port);
}

/// This open has ended, or came to nothing.
fn release(open: usize) {
    if let Some(bus) = BUS.lock().as_mut() {
        bus.held.retain(|(held, ..)| *held != open);
    }
}

fn take_at(slot: &mut Option<(usize, Hook)>, at: usize) -> Option<Hook> {
    match slot.take() {
        Some((n, hook)) if n == at => Some(hook),
        other => {
            *slot = other;
            None
        }
    }
}

fn run_hook(take: impl FnOnce(&mut Bus) -> Option<Hook>) {
    let hook = BUS.lock().as_mut().and_then(take);
    if let Some(hook) = hook {
        hook();
    }
}

fn closed(open: usize) {
    release(open);
    run_hook(|bus| take_at(&mut bus.on_close, open));
}

fn built() {
    run_hook(|bus| {
        bus.built += 1;
        take_at(&mut bus.on_build, bus.built - 1)
    });
}

pub(super) fn opened_ports() -> Vec<Option<&'static str>> {
    BUS.lock()
        .as_ref()
        .unwrap()
        .opens
        .iter()
        .map(|(_, port)| *port)
        .collect()
}

fn selectors() -> Vec<Option<String>> {
    let bus = BUS.lock();
    bus.as_ref()
        .unwrap()
        .opens
        .iter()
        .map(|(selector, _)| selector.clone())
        .collect()
}

/// `change` runs once, at the next open.
pub(super) fn on_open(change: impl FnOnce() + Send + 'static) {
    BUS.lock().as_mut().unwrap().on_open = Some(Box::new(change));
}

pub(super) fn on_close(open: usize, change: impl FnOnce() + Send + 'static) {
    BUS.lock().as_mut().unwrap().on_close = Some((open, Box::new(change)));
}

pub(super) fn on_build(element: usize, change: fn()) {
    BUS.lock().as_mut().unwrap().on_build = Some((element, Box::new(change)));
}

/// The file `device` names on a bench that has device files.
pub(super) fn device_file(device: &str) -> Option<PathBuf> {
    let files = BUS.lock().as_ref()?.root.join("dev");
    files
        .is_dir()
        .then(|| files.join(device.trim_start_matches("/dev/")))
}

fn root() -> PathBuf {
    BUS.lock().as_ref().unwrap().root.clone()
}

/// A unit of the one model these tests use at `port`, in sysfs and on the bus, listed
/// `first` or last. Returns its interface directory, where a node's class link points.
pub(super) fn plug(
    port: &'static str,
    busnum: &'static str,
    devnum: &'static str,
    serial: &'static str,
    first: bool,
) -> PathBuf {
    let root = root();
    let device = root.join(format!("sys/devices/usb{busnum}/{port}"));
    let interface = device.join(format!("{port}:1.0"));
    std::fs::create_dir_all(&interface).unwrap();
    for (name, value) in [
        ("idVendor", "2ca3"),
        ("idProduct", "0023"),
        ("serial", serial),
        ("busnum", busnum),
        ("devnum", devnum),
    ] {
        std::fs::write(device.join(name), format!("{value}\n")).unwrap();
    }
    // Udev's record of the unit has its serial too, without a lock on the unit.
    let number = |value: &str| value.parse::<u32>().unwrap();
    let minor = (number(busnum) - 1) * 128 + number(devnum) - 1;
    std::fs::write(device.join("dev"), format!("189:{minor}\n")).unwrap();
    let udev = root.join("run/udev/data");
    std::fs::create_dir_all(&udev).unwrap();
    let record = format!("E:ID_SERIAL_SHORT={serial}\n");
    std::fs::write(udev.join(format!("c189:{minor}")), record).unwrap();
    let index = root.join("sys/bus/usb/devices").join(port);
    let _ = std::fs::remove_file(&index);
    std::os::unix::fs::symlink(&device, index).unwrap();
    let unit = Unit {
        port,
        busnum,
        devnum,
        serial,
    };
    let mut bus = BUS.lock();
    let units = &mut bus.as_mut().unwrap().units;
    if first {
        units.insert(0, unit);
    } else {
        units.push(unit);
    }
    interface
}

/// Discovery's record of the unit behind `interface`, node `id`, with the attachment
/// it verified there.
pub(super) fn discovered(id: &str, port: &str, interface: &Path) -> DiscoveredDevice {
    let root = root();
    let node = root
        .join("sys/class/video4linux")
        .join(id.trim_start_matches("/dev/"));
    std::fs::create_dir_all(&node).unwrap();
    let _ = std::fs::remove_file(node.join("device"));
    std::os::unix::fs::symlink(interface, node.join("device")).unwrap();
    let mut camera = DiscoveredDevice {
        id: id.into(),
        path: Some(id.into()),
        ..dual_codec_device()
    }
    .with_physical_group_id(&format!("usb:{port}"));
    camera.platform_hints.vendor_id = Some("2ca3".into());
    camera.platform_hints.product_id = Some("0023".into());
    // udev's ID_SERIAL: each record's own identity, kept across re-discovery.
    camera.serial = Some(format!("UVC_Camera_{}", id.trim_start_matches("/dev/")));
    let serial = std::fs::read_to_string(interface.parent().unwrap().join("serial"));
    camera.portable_serial = serial.ok().map(|serial| serial.trim().to_string());
    camera.usb_attachment = UsbAttachment::for_node(&root, &camera);
    assert!(camera.usb_attachment.is_some(), "discovery verified {id}");
    camera
}

/// A synthetic `/sys` under `root` with camera A alone on the bus; discovery's record
/// of it.
pub(super) fn bench(root: &Path) -> DiscoveredDevice {
    for dir in ["sys/bus/usb/devices", "sys/class/video4linux"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    *SYSFS_ROOT.lock() = Some(root.to_path_buf());
    *BUS.lock() = Some(Bus {
        root: root.to_path_buf(),
        ..Bus::default()
    });
    let interface = plug("5-1", "5", "4", SERIAL, false);
    discovered(A, "5-1", &interface)
}

fn a_on_the_bus(change: impl FnOnce(&mut Vec<Unit>)) {
    change(&mut BUS.lock().as_mut().unwrap().units);
}

/// The twin: same model and serial, on port 6-1, listed first by libusb.
pub(super) fn plug_twin_first() {
    plug("6-1", "6", "9", SERIAL, true);
}

/// A re-enumerated on its port at a new address.
fn renumber_a() {
    std::fs::write(root().join("sys/devices/usb5/5-1/devnum"), "8\n").unwrap();
    a_on_the_bus(|units| {
        for unit in units.iter_mut().filter(|unit| unit.port == "5-1") {
            unit.devnum = "8";
        }
    });
}

/// A re-enumerated at a new address, the twin listed first.
pub(super) fn move_a() {
    renumber_a();
    plug_twin_first();
}

/// The kernel no longer shows A at its port; libusb still lists it.
fn lose_proof_of_a() {
    std::fs::remove_file(root().join("sys/bus/usb/devices/5-1")).unwrap();
}

/// libusb no longer lists A; its sysfs directory is still there.
pub(super) fn a_leaves_the_bus() {
    a_on_the_bus(|units| units.retain(|unit| unit.port != "5-1"));
}

pub(super) fn unplug_a() {
    let root = root();
    std::fs::remove_file(root.join("sys/bus/usb/devices/5-1")).unwrap();
    leaves_sysfs(&root.join("sys/devices/usb5/5-1"));
    a_leaves_the_bus();
}

/// Takes a USB unit out of sysfs. The kernel gives no later unit the inode number of an earlier
/// one, but the filesystem these tests run on can. So the old directory stays, out of the way.
pub(super) fn leaves_sysfs(unit: &Path) {
    let gone = root().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    let count = std::fs::read_dir(&gone).unwrap().count();
    std::fs::rename(unit, gone.join(count.to_string())).unwrap();
}

/// C, at 7-1, unplugged.
fn unplug_c() {
    std::fs::remove_file(root().join("sys/bus/usb/devices/7-1")).unwrap();
    a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
}

/// C, at 7-1, re-enumerated on its port at a new address.
fn renumber_c() {
    std::fs::write(root().join("sys/devices/usb7/7-1/devnum"), "5\n").unwrap();
    a_on_the_bus(|units| {
        for unit in units.iter_mut().filter(|unit| unit.port == "7-1") {
            unit.devnum = "5";
        }
    });
}

/// The unit at A's port now reports another model than A's record names.
fn a_reports_another_model() {
    let device = root().join("sys/devices/usb5/5-1");
    std::fs::write(device.join("idVendor"), "19f7\n").unwrap();
    std::fs::write(device.join("idProduct"), "0080\n").unwrap();
}

/// The unit at A's port now reports another product of A's vendor.
fn a_reports_another_product() {
    std::fs::write(root().join("sys/devices/usb5/5-1/idProduct"), "0080\n").unwrap();
}

/// A unplugged and its twin plugged into the same port at the same address: only the
/// kernel's device object is new.
pub(super) fn replace_a_by_twin() {
    let usb5 = root().join("sys/devices/usb5");
    let twin = usb5.join("twin");
    std::fs::create_dir_all(twin.join("5-1:1.0")).unwrap();
    for (name, value) in [
        ("idVendor", "2ca3"),
        ("idProduct", "0023"),
        ("serial", SERIAL),
        ("busnum", "5"),
        ("devnum", "4"),
    ] {
        std::fs::write(twin.join(name), format!("{value}\n")).unwrap();
    }
    leaves_sysfs(&usb5.join("5-1"));
    std::fs::rename(&twin, usb5.join("5-1")).unwrap();
    a_on_the_bus(|units| {
        for unit in units.iter_mut().filter(|unit| unit.port == "5-1") {
            unit.port = "twin at 5-1";
        }
    });
}

/// Camera C at 7-1, a model that sends H.265 only.
fn h265_camera() -> DiscoveredDevice {
    let interface = plug("7-1", "7", "3", "Z9Y8X7W6V5", false);
    h265_only(discovered(C, "7-1", &interface))
}

/// `camera` with the one H.265 mode the stand-ins send.
fn h265_only(camera: DiscoveredDevice) -> DiscoveredDevice {
    let entries = vec![CapsEntry::new("video/x-h265")
        .dims(640, 480)
        .framerate("30/1")];
    camera
        .with_caps(CapsSummary::from_entries(&entries))
        .with_caps_entries(entries)
}

mod camera {
    use super::*;

    /// Takes its picture from a test source; `index` decides which unit it opens.
    #[derive(Default)]
    pub struct Camera {
        index: parking_lot::Mutex<Option<String>>,
        open: parking_lot::Mutex<Option<usize>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Camera {
        const NAME: &'static str = "CerastreamFirstMatchUvcCamera";
        type Type = super::FirstMatchCamera;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Camera {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: std::sync::OnceLock<Vec<glib::ParamSpec>> =
                std::sync::OnceLock::new();
            PROPERTIES.get_or_init(|| vec![glib::ParamSpecString::builder("index").build()])
        }
        fn set_property(&self, _: usize, value: &glib::Value, _: &glib::ParamSpec) {
            *self.index.lock() = value.get().unwrap();
        }
        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            self.index.lock().to_value()
        }

        // Fixed orientation needs an explicit plugin verdict before the probe.
        fn signals() -> &'static [glib::subclass::Signal] {
            use cerastream_core::sources::DELIVERABLE_FILTER_SIGNAL;
            use glib::subclass::Signal;
            static SIGNALS: std::sync::OnceLock<Vec<Signal>> = std::sync::OnceLock::new();
            SIGNALS.get_or_init(|| {
                vec![Signal::builder(DELIVERABLE_FILTER_SIGNAL)
                    .param_types([
                        gst::Caps::static_type(),
                        u32::static_type(),
                        u32::static_type(),
                    ])
                    .return_type::<gst::Caps>()
                    .run_last()
                    .action()
                    .class_handler(|args| Some(args[1].clone()))
                    .build()]
            })
        }

        fn constructed(&self) {
            self.parent_constructed();
            // The clock that paces the camera: one tiny frame per access unit.
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", true)
                .build()
                .unwrap();
            let raw = gst::ElementFactory::make("capsfilter")
                .property_from_str("caps", TICK)
                .build()
                .unwrap();
            let encoder = replaying(
                RECORDED.get().expect("recorded before a test runs").clone(),
                true,
            );
            let chain = [&source, &raw, &encoder];
            let bin = self.obj();
            bin.add_many(chain).unwrap();
            gst::Element::link_many(chain).unwrap();
            let pad = gst::GhostPad::from_template_with_target(
                &bin.pad_template("src").unwrap(),
                &encoder.static_pad("src").unwrap(),
            )
            .unwrap();
            bin.add_pad(&pad).unwrap();
            super::built();
        }
    }
    impl GstObjectImpl for Camera {}
    impl ElementImpl for Camera {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: std::sync::OnceLock<Vec<gst::PadTemplate>> =
                std::sync::OnceLock::new();
            TEMPLATES.get_or_init(|| {
                vec![gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &"video/x-h264; video/x-h265".parse::<gst::Caps>().unwrap(),
                )
                .unwrap()]
            })
        }

        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::NullToReady {
                super::run_hook(|bus| {
                    bus.ready += 1;
                    take_at(&mut bus.on_ready, bus.ready - 1)
                });
                let index = self.index.lock().clone();
                let gone = BUS
                    .lock()
                    .as_ref()
                    .is_some_and(|bus| bus.opens_in_ready && bus.port(index.as_deref()).is_none());
                if gone {
                    gst::element_imp_error!(
                        self,
                        gst::ResourceError::NotFound,
                        ["Cannot open {index:?}"]
                    );
                    return Err(gst::StateChangeError);
                }
            }
            if step == gst::StateChange::ReadyToPaused {
                let index = self.index.lock().clone();
                let (open, port, free) = super::open(index.as_deref());
                if port.is_none() {
                    gst::element_imp_error!(
                        self,
                        gst::ResourceError::NotFound,
                        ["No UVC device matching {index:?}"]
                    );
                    return Err(gst::StateChangeError);
                }
                super::run_hook(|bus| bus.on_open.take());
                if !free {
                    gst::element_imp_error!(self, gst::ResourceError::Busy, ["camera is open"]);
                    return Err(gst::StateChangeError);
                }
                let fault = BUS.lock().as_ref().unwrap().fault;
                if let Some(fault) = fault.filter(|_| port == Some("5-1")) {
                    if fault == replug_start::Fault::Busy {
                        super::release(open);
                        gst::element_imp_error!(self, gst::ResourceError::Busy, ["camera busy"]);
                        return Err(gst::StateChangeError);
                    }
                    if open == 0 || fault == replug_start::Fault::Persistent {
                        super::release(open);
                        gst::element_imp_error!(
                            self,
                            gst::StreamError::Format,
                            ["invalid first access unit"]
                        );
                        return Err(gst::StateChangeError);
                    }
                }
                let sizes = BUS.lock().as_ref().unwrap().sizes_of_a;
                if let Some(sizes) = sizes.filter(|_| port == Some("5-1")) {
                    keep_sizes(self.obj().upcast_ref(), sizes);
                }
                *self.open.lock() = Some(open);
                BUS.lock()
                    .as_mut()
                    .unwrap()
                    .last_open
                    .set(Some(&self.obj()));
            }
            let done = self.parent_change_state(step);
            if step == gst::StateChange::PausedToReady {
                let open = self.open.lock().take();
                if let Some(open) = open {
                    super::closed(open);
                }
            }
            done
        }
    }
    impl BinImpl for Camera {}
}

glib::wrapper! {
    pub struct FirstMatchCamera(ObjectSubclass<camera::Camera>)
        @extends gst::Bin, gst::Element, gst::Object;
}

mod decoder {
    use super::*;

    /// A capture leg's decoder: consumes the camera's stream, emits the leg's raw
    /// picture, whatever decoders the host has.
    #[derive(Default)]
    pub struct Decoder;

    #[glib::object_subclass]
    impl ObjectSubclass for Decoder {
        const NAME: &'static str = "CerastreamIdentityStandInDecoder";
        type Type = super::StandInDecoder;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for Decoder {
        fn constructed(&self) {
            self.parent_constructed();
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                .unwrap();
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", true)
                .build()
                .unwrap();
            let raw = gst::ElementFactory::make("capsfilter")
                .property_from_str(
                    "caps",
                    "video/x-raw,format=I420,width=640,height=480,framerate=30/1",
                )
                .build()
                .unwrap();
            let bin = self.obj();
            bin.add_many([&sink, &source, &raw]).unwrap();
            source.link(&raw).unwrap();
            // This stand-in makes its own pictures independently of the fake camera.
            if std::mem::take(&mut BUS.lock().as_mut().unwrap().silence_next_decoder) {
                raw.static_pad("src")
                    .unwrap()
                    .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
            }
            if std::mem::take(&mut BUS.lock().as_mut().unwrap().end_next_decoder) {
                source.set_property("num-buffers", 0);
            }
            for (template, target) in [
                ("sink", sink.static_pad("sink").unwrap()),
                ("src", raw.static_pad("src").unwrap()),
            ] {
                let pad = gst::GhostPad::from_template_with_target(
                    &bin.pad_template(template).unwrap(),
                    &target,
                )
                .unwrap();
                bin.add_pad(&pad).unwrap();
            }
        }
    }
    impl GstObjectImpl for Decoder {}
    impl ElementImpl for Decoder {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: std::sync::OnceLock<gst::subclass::ElementMetadata> =
                std::sync::OnceLock::new();
            Some(METADATA.get_or_init(|| {
                gst::subclass::ElementMetadata::new(
                    "Stand-in decoder",
                    "Codec/Decoder/Video",
                    "Emits a raw test picture for a compressed camera",
                    "cerastream tests",
                )
            }))
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: std::sync::OnceLock<Vec<gst::PadTemplate>> =
                std::sync::OnceLock::new();
            TEMPLATES.get_or_init(|| {
                [
                    (
                        "sink",
                        gst::PadDirection::Sink,
                        "video/x-h264; video/x-h265",
                    ),
                    ("src", gst::PadDirection::Src, "video/x-raw"),
                ]
                .map(|(name, direction, caps)| {
                    gst::PadTemplate::new(
                        name,
                        direction,
                        gst::PadPresence::Always,
                        &caps.parse::<gst::Caps>().unwrap(),
                    )
                    .unwrap()
                })
                .to_vec()
            })
        }
    }
    impl BinImpl for Decoder {}
}

glib::wrapper! {
    pub struct StandInDecoder(ObjectSubclass<decoder::Decoder>)
        @extends gst::Bin, gst::Element, gst::Object;
}

/// A camera mode: media type, width, height.
type Mode = (&'static str, i32, i32);

/// The modes the stand-in camera sends. A leg asking for another links, and is
/// refused once it negotiates, as by a camera without that mode.
const MODES: [Mode; 5] = [
    ("video/x-h264", 640, 480),
    ("video/x-h264", 852, 480),
    ("video/x-h264", 1920, 1080),
    ("video/x-h265", 640, 480),
    ("video/x-h265", 852, 480),
];

fn mode_caps((media, width, height): Mode) -> String {
    format!("{media},stream-format=byte-stream,alignment=au,width={width},height={height},framerate=30/1")
}

/// Ten access units of each mode, a keyframe first, encoded once before a test runs.
static RECORDED: std::sync::OnceLock<Vec<Recording>> = std::sync::OnceLock::new();

fn record_modes() -> Vec<Recording> {
    MODES
        .iter()
        .map(|&mode| {
            let (media, width, height) = mode;
            let encoder = if media == "video/x-h264" {
                "x264enc tune=zerolatency speed-preset=ultrafast key-int-max=10"
            } else {
                "x265enc tune=zerolatency speed-preset=ultrafast key-int-max=10"
            };
            let (_, units) = record(
                &format!(
                    "video/x-raw,format=I420,width={width},height={height},framerate=30/1 ! \
                     {encoder} ! {}",
                    mode_caps(mode)
                ),
                10,
            );
            (mode_caps(mode).parse().unwrap(), units)
        })
        .collect()
}

/// How long a child may run before it is killed: plain `cargo test` would wait for a
/// hung one forever. Far above what the longest of these tests takes.
const CHILD_BOUND: Duration = Duration::from_secs(120);

/// Whether this is the child that runs `module`'s `test`: the stand-ins replace
/// process-wide registry entries, which `cargo test` shares between all tests.
pub(super) fn in_own_process(module: &str, test: &str) -> bool {
    const CHILD: &str = "CERASTREAM_CAMERA_IDENTITY_TEST";
    if std::env::var_os(CHILD).is_some() {
        gst::init().unwrap();
        gst::Element::register(
            None,
            "libuvch264src",
            gst::Rank::NONE,
            FirstMatchCamera::static_type(),
        )
        .unwrap();
        // A leg decodes with the highest-ranked decoder the registry offers.
        for factory in gst::ElementFactory::factories_with_type(
            gst::ElementFactoryType::DECODER,
            gst::Rank::NONE,
        ) {
            factory.set_rank(gst::Rank::NONE);
        }
        gst::Element::register(
            None,
            "cerastreamstandindecoder",
            gst::Rank::PRIMARY,
            StandInDecoder::static_type(),
        )
        .unwrap();
        RECORDED.get_or_init(record_modes);
        return true;
    }
    let (_, module) = module.split_once("::").unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(CHILD, "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = rustix::process::Pid::from_child(&child);
    let (ended, end) = std::sync::mpsc::channel();
    std::thread::spawn(move || ended.send(child.wait_with_output()));
    let in_time = end.recv_timeout(CHILD_BOUND);
    let hung = in_time.is_err();
    let output = in_time.unwrap_or_else(|_| {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        end.recv().unwrap()
    });
    let output = output.unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !hung && output.status.success() && stdout.contains("1 passed"),
        "{test}, hung {hung}:\n{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

struct Connecting;
impl Transport for Connecting {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        run_hook(|bus| bus.on_connect.take());
        if std::mem::take(&mut BUS.lock().as_mut().unwrap().fail_next_connect) {
            return Err(TransportError::Connect(-1));
        }
        Ok(())
    }
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        let first = BUS.lock().as_mut().unwrap().first_payload.take();
        if let Some(sent) = first {
            sent.send(payload.len()).unwrap();
        }
        Ok(payload.len())
    }
    /// No statistics: the bitrate loop leaves the floor the launch set in place.
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Err(TransportError::NotConnected)
    }
    fn set_input_rate_floor(&self, kbps: u32) {
        BUS.lock().as_mut().unwrap().paced = Some(kbps);
    }
    fn stop(&self) {
        BUS.lock().as_mut().unwrap().transport_stops += 1;
    }
}

fn engine_with(fixture: &Fixture, cameras: Vec<DiscoveredDevice>) -> Engine {
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(Connecting));
    *engine.device_registry_guard() = registry_with_devices(cameras);
    engine
}

fn active_input(engine: &Engine) -> Option<String> {
    let inner = engine.inner.lock();
    inner
        .session
        .as_ref()
        .expect("a live session")
        .active_encode()
        .active_input
}

/// The inputs the session waits for, and why each is unavailable.
fn waiting(engine: &Engine) -> (Vec<String>, Vec<Option<CaptureCause>>) {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    let lost = session.cameras.lost();
    let causes = lost.iter().map(|id| {
        let ctx = session.rebind.as_ref();
        ctx.and_then(|ctx| ctx.capture_causes.get(id).copied())
    });
    let causes = causes.collect();
    (lost, causes)
}

#[derive(Debug, Clone, Copy)]
enum When {
    BeforeStart,
    /// The probe has closed the camera; the live leg is not built yet.
    AfterProbe,
    /// The live leg is built and waits for the transport to connect.
    DuringConnect,
}

fn schedule(when: When, change: fn()) {
    match when {
        When::BeforeStart => change(),
        When::AfterProbe => on_close(0, change),
        When::DuringConnect => BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(change)),
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Streams(Option<String>),
    Unavailable(Vec<CaptureCauseEntry>),
    Failed,
}

/// A Start's passthrough mode, when A changes, the change, its name, and the ports
/// the Start opened.
type MovedCase = (
    Option<&'static str>,
    When,
    fn(),
    &'static str,
    Vec<Option<&'static str>>,
);

fn changed() -> Verdict {
    Verdict::Unavailable(vec![CaptureCauseEntry {
        device: A.into(),
        cause: CaptureCause::SourceChanged,
    }])
}

async fn start(engine: &Engine, passthrough: Option<&str>) -> Verdict {
    let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
    params.input_id = Some(A.into());
    match engine.start(params).await {
        Ok(_) => {
            let reported = active_input(engine);
            engine.stop(None).await.expect("the stream stops");
            Verdict::Streams(reported)
        }
        Err(EngineError::CaptureUnavailable { capture_causes, .. }) => {
            Verdict::Unavailable(capture_causes)
        }
        Err(_) => Verdict::Failed,
    }
}

/// The ports a Start of A opened and what it reported, with `change` made `when`.
async fn start_with(
    passthrough: Option<&str>,
    when: When,
    change: fn(),
) -> (Vec<Option<&'static str>>, Verdict) {
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let engine = engine_with(&fixture, vec![a]);
    schedule(when, change);
    let verdict = start(&engine, passthrough).await;
    eprintln!("selectors: {:?}", selectors());
    (opened_ports(), verdict)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_streams_the_probed_camera_when_its_twin_arrives() {
    if !in_own_process(
        module_path!(),
        "a_start_streams_the_probed_camera_when_its_twin_arrives",
    ) {
        return;
    }
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for passthrough in [None, Some("on")] {
        for when in [When::BeforeStart, When::AfterProbe, When::DuringConnect] {
            let case = format!("passthrough {passthrough:?}, twin {when:?}");
            let (opened, verdict) = start_with(passthrough, when, plug_twin_first).await;
            outcomes.push((case.clone(), opened, verdict));
            let streams_a = Verdict::Streams(Some(A.to_string()));
            expected.push((case, vec![Some("5-1"); 2], streams_a));
        }
    }
    assert_eq!(outcomes, expected, "the probe and the live leg both open A");
}

/// A moved after discovery verified it, its proof lost while libusb still lists it,
/// replaced by its twin at its own port and address, or its port now reporting
/// another model: the Start refuses A as `source-changed` and opens nothing after
/// the change, neither A's old route nor another unit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_camera_is_unavailable_never_reopened_by_another_match() {
    if !in_own_process(
        module_path!(),
        "a_moved_camera_is_unavailable_never_reopened_by_another_match",
    ) {
        return;
    }
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    let probed = || vec![Some("5-1")];
    let twin = "replaced by its twin at its address";
    let cases: [MovedCase; 12] = [
        (None, When::BeforeStart, move_a, "moved", vec![]),
        (
            None,
            When::BeforeStart,
            a_reports_another_product,
            "now another product of its vendor",
            vec![],
        ),
        (None, When::DuringConnect, replace_a_by_twin, twin, probed()),
        (
            Some("on"),
            When::DuringConnect,
            replace_a_by_twin,
            twin,
            probed(),
        ),
        (
            None,
            When::BeforeStart,
            a_reports_another_model,
            "now another model",
            vec![],
        ),
        (None, When::AfterProbe, move_a, "moved", probed()),
        (None, When::DuringConnect, move_a, "moved", probed()),
        (
            None,
            When::DuringConnect,
            lose_proof_of_a,
            "proof lost",
            probed(),
        ),
        (Some("on"), When::BeforeStart, move_a, "moved", vec![]),
        (Some("on"), When::AfterProbe, move_a, "moved", probed()),
        (Some("on"), When::DuringConnect, move_a, "moved", probed()),
        (
            Some("on"),
            When::DuringConnect,
            lose_proof_of_a,
            "proof lost",
            probed(),
        ),
    ];
    for (passthrough, when, change, what, opened) in cases {
        let case = format!("passthrough {passthrough:?}, A {what} {when:?}");
        let outcome = start_with(passthrough, when, change).await;
        outcomes.push((case.clone(), outcome));
        expected.push((case, (opened, changed())));
    }
    assert_eq!(
        outcomes, expected,
        "refused as source-changed, never opened again"
    );
}

fn input_codec(engine: &Engine) -> Option<String> {
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    session.active_encode().input_codec
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_switch_reports_the_new_camera_codec() {
    if !in_own_process(module_path!(), "live_switch_reports_the_new_camera_codec") {
        return;
    }
    let fixture = Fixture::new();
    let engine = engine_with(&fixture, vec![bench(fixture.root()), h265_camera()]);
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine.start(params).await.unwrap();
    assert_eq!(input_codec(&engine).as_deref(), Some("h264"));
    engine
        .switch_input(SwitchInputParams {
            input_id: C.into(),
            mode: InputMode::Manual,
        })
        .await
        .unwrap();
    let switched = (active_input(&engine), input_codec(&engine));
    engine.stop(None).await.unwrap();
    assert_eq!(switched, (Some(C.into()), Some("h265".into())));
}

type Events = tokio::sync::broadcast::Receiver<Arc<cerastream_ipc::EventEnvelope>>;

fn events_of(engine: &Engine) -> Events {
    let bus = cerastream_ipc::EventBus::new();
    let events = bus.subscribe();
    engine.set_bus(bus);
    events
}

/// The capture notices published so far: whether each says the operator's own pick is
/// the camera that is unavailable, why, and its words.
fn camera_notices(events: &mut Events) -> Vec<(bool, Option<CaptureCause>, String)> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match &event.params {
            Event::Error {
                selected,
                capture_cause,
                reason: Some(reason),
                ..
            } => Some((*selected, *capture_cause, reason.clone())),
            _ => None,
        })
        .collect()
}

/// Discovery lists `cameras` again, each verified where it stands now.
fn rediscover(engine: &Engine, cameras: &[DiscoveredDevice]) {
    let fresh = cameras.iter().cloned().map(|mut camera| {
        camera.usb_attachment = UsbAttachment::for_node(&root(), &camera);
        assert!(camera.usb_attachment.is_some(), "verified {}", camera.id);
        camera
    });
    *engine.device_registry_guard() = registry_with_devices(fresh.collect());
}

/// The live session's rebind clock, stepped by the test.
pub(super) fn rebind_clock(engine: &Engine) -> Arc<parking_lot::Mutex<Instant>> {
    let now = Arc::new(parking_lot::Mutex::new(Instant::now()));
    let read = Arc::clone(&now);
    let mut inner = engine.inner.lock();
    let session = inner.session.as_mut().expect("a live session");
    let ctx = session.rebind.as_mut().expect("a rebind context");
    ctx.test_clock = Some(Arc::new(move || *read.lock()));
    now
}

fn picked_params() -> serde_json::Value {
    serde_json::json!({
        "pipeline": "libuvch264", "input_id": A, "codec": "h264",
        "framerate": 30, "resolution": "1920x1080", "video_passthrough": "auto",
        "srt": {"host":"127.0.0.1", "port":9000, "latency_ms":200},
        "bitrate": {"min_bitrate":300, "max_bitrate":6000, "balancer":"adaptive"},
        "audio":{"mode":"none"}
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_start_refuses_a_moved_pick_even_with_a_playable_twin() {
    if !in_own_process(
        module_path!(),
        "prepared_start_refuses_a_moved_pick_even_with_a_playable_twin",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let mut twin = discovered(C, "6-1", &plug("6-1", "6", "9", SERIAL, true));
    twin.serial.clone_from(&a.serial);
    let engine = Arc::new(engine_with(&fixture, vec![a, twin]));
    schedule(When::DuringConnect, renumber_a);
    let (sent, mut payload) = tokio::sync::oneshot::channel();
    BUS.lock().as_mut().unwrap().first_payload = Some(sent);
    let reply = super::attempt_start::prepared_start(Arc::clone(&engine), picked_params()).await;
    if reply["result"]["state"] == "streaming" {
        let bytes = tokio::time::timeout(Duration::from_secs(3), &mut payload)
            .await
            .unwrap()
            .unwrap();
        let active = active_input(&engine).unwrap();
        let selected = {
            let inner = engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            let switch = session.switch.as_ref().unwrap();
            switch.property::<Option<gst::Pad>>("active-pad") == session.leg_pad(&active).cloned()
        };
        engine.stop(None).await.unwrap();
        panic!("refused pick streamed {bytes} bytes on {active}, pad matches: {selected}: {reply}");
    }
    engine
        .teardown_bounded(Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(
        reply["error"]["data"]["capture_causes"],
        serde_json::json!([{"device": A, "cause": "source-changed"}]),
        "{reply}"
    );
    assert_eq!(opened_ports(), [Some("5-1"), Some("6-1")]);
    assert_eq!(BUS.lock().as_ref().unwrap().transport_stops, 1);
    assert!(matches!(
        payload.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

/// A Start with camera C, which sends H.265, also listed; the operator picks A, or
/// leaves the pick to the engine. A moving while the transport connects leaves the
/// Start exactly as A refused at its probe does: a typed failure if A was picked,
/// otherwise C on air with its own codec, even after A rejoins and the dwell passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_moved_during_connect_degrades_the_start_as_a_refused_probe_does() {
    if !in_own_process(
        module_path!(),
        "a_camera_moved_during_connect_degrades_the_start_as_a_refused_probe_does",
    ) {
        return;
    }
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for picked in [Some(A), None] {
        for (when, opened) in [
            (When::BeforeStart, vec![Some("7-1"); 2]),
            (
                When::DuringConnect,
                vec![Some("5-1"), Some("7-1"), Some("7-1")],
            ),
        ] {
            let fixture = Fixture::new();
            let a = bench(fixture.root());
            let c = h265_camera();
            let engine = engine_with(&fixture, vec![a, c.clone()]);
            let mut events = events_of(&engine);
            schedule(when, move_a);
            let mut params = uvc_start(&dual_codec_device(), "fixed", None);
            params.input_id = picked.map(str::to_string);
            let started = engine.start(params).await;
            if picked.is_some() {
                let Err(EngineError::CaptureUnavailable { capture_causes, .. }) = started else {
                    panic!("refused pick must fail Start: {started:?}");
                };
                assert_eq!(Verdict::Unavailable(capture_causes), changed());
                assert_eq!(opened_ports(), opened[..opened.len() - 1]);
                assert!(camera_notices(&mut events).is_empty());
                assert_eq!(engine.inner.lock().state, StreamState::Idle);
                continue;
            }
            let at_start = started
                .as_ref()
                .map(|_| {
                    let notices = camera_notices(&mut events);
                    let told = notices.iter().map(|(own, cause, _)| (*own, *cause));
                    let status = (input_codec(&engine), opened_ports(), told.collect());
                    (active_input(&engine), waiting(&engine), status)
                })
                .map_err(ToString::to_string);
            let back = if started.is_ok() {
                // Discovery lists A again; it rejoins, then the dwell passes.
                let clock = rebind_clock(&engine);
                let fresh = discovered(A, "5-1", &root().join("sys/devices/usb5/5-1/5-1:1.0"));
                *engine.device_registry_guard() = registry_with_devices(vec![fresh, c]);
                engine.capture_rebind_tick();
                assert_eq!(waiting(&engine), (vec![], vec![]), "A rejoined");
                *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
                engine.capture_rebind_tick();
                let back = active_input(&engine);
                let codec = input_codec(&engine);
                engine.stop(None).await.expect("the stream stops");
                assert_eq!(codec.as_deref(), Some("h265"));
                back
            } else {
                None
            };
            eprintln!("selectors: {:?}", selectors());
            let case = format!("picked {picked:?}, A moved {when:?}");
            outcomes.push((case.clone(), at_start, back));
            let refused = (vec![A.to_string()], vec![Some(CaptureCause::SourceChanged)]);
            let told: Vec<_> = vec![(picked.is_some(), Some(CaptureCause::SourceChanged))];
            let status = (Some("h265".to_string()), opened, told);
            let start = Ok((Some(C.to_string()), refused, status));
            expected.push((case, start, Some(C.to_string())));
        }
    }
    assert_eq!(outcomes, expected);
}

/// The device list holds microphones too. One named as the camera is no camera at all,
/// and must not open whichever USB camera comes first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_microphone_named_as_the_camera_opens_none() {
    if !in_own_process(
        module_path!(),
        "a_microphone_named_as_the_camera_opens_none",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let engine = engine_with(&fixture, vec![a.clone()]);
    let microphone = DiscoveredDevice::audio("Fixture mic", "hw:4,0")
        .with_alsa_card_id("Mic4")
        .with_id("hw:CARD=Mic4");
    fixture.list_card(&engine, microphone);
    let mut params = uvc_start(&a, "fixed", Some("off"));
    params.input_id = Some("hw:CARD=Mic4".into());
    let started = engine.start(params).await;
    assert!(
        matches!(&started, Err(EngineError::DeviceNotFound(id)) if id == "hw:CARD=Mic4"),
        "{started:?}"
    );
    assert!(engine.inner.lock().session.is_none());
    // An open without an address takes the first camera on the bus.
    assert!(selectors().iter().all(Option::is_some), "{:?}", selectors());
}

/// The last check has passed and the program is opening its cameras. Unplugging the
/// unused one now is that camera's own loss: A streams and C stays rejoinable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spare_unplugged_at_its_own_open_never_fails_the_pick() {
    if !in_own_process(
        module_path!(),
        "a_spare_unplugged_at_its_own_open_never_fails_the_pick",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let c = h265_camera();
    let engine = Arc::new(engine_with(&fixture, vec![a.clone(), c]));
    let (sent, payload) = tokio::sync::oneshot::channel();
    {
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.first_payload = Some(sent);
        // One probe of each camera came first.
        bus.on_ready = Some((2, Box::new(unplug_c)));
    }
    let started = engine.start(uvc_start(&a, "fixed", Some("off"))).await;
    assert!(BUS.lock().as_ref().unwrap().on_ready.is_none());
    assert_eq!(started.unwrap().state, StreamState::Streaming);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert_eq!(waiting(&engine).0, [C]);
    let sent = tokio::time::timeout(Duration::from_secs(3), payload).await;
    assert!(sent.unwrap().unwrap() > 0);
    // A probe of each, the open C failed, and one more of A without C: a USB camera
    // can refuse a needless quick reopen.
    let once_more = [Some("5-1"), Some("7-1"), Some("5-1"), None, Some("5-1")];
    assert_eq!(opened_ports(), once_more);
    engine.stop(None).await.unwrap();
    engine
        .teardown_bounded(Duration::from_secs(10))
        .await
        .expect("both cameras close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_refusals_hold_the_pick_even_with_a_playable_third_camera() {
    if !in_own_process(
        module_path!(),
        "two_refusals_hold_the_pick_even_with_a_playable_third_camera",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let c = h265_camera();
    let third = discovered(
        "/dev/video4",
        "9-1",
        &plug("9-1", "9", "2", "E5E6E7E8E9", false),
    );
    let cameras = [a, c, third];
    let engine = engine_with(&fixture, cameras.to_vec());
    let mut events = events_of(&engine);
    renumber_a();
    schedule(When::DuringConnect, renumber_c);
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    let Err(EngineError::CaptureUnavailable { capture_causes, .. }) =
        engine.start(params.clone()).await
    else {
        panic!("a playable third camera cannot substitute for A");
    };
    assert_eq!(
        capture_causes,
        [A, C].map(|id| CaptureCauseEntry {
            device: id.into(),
            cause: CaptureCause::SourceChanged,
        })
    );
    assert!(camera_notices(&mut events).is_empty());
    params.input_id = None;
    engine
        .start(params)
        .await
        .expect("Auto can use the third camera");
    assert_eq!(active_input(&engine).as_deref(), Some("/dev/video4"));
    assert_eq!(
        waiting(&engine),
        (
            vec![A.into(), C.into()],
            vec![Some(CaptureCause::SourceChanged); 2]
        )
    );
    let told: Vec<_> = camera_notices(&mut events)
        .into_iter()
        .map(|(own, _, _)| own)
        .collect();
    assert_eq!(told, [false, false]);
    let clock = rebind_clock(&engine);
    rediscover(&engine, &cameras);
    engine.capture_rebind_tick();
    assert!(waiting(&engine).0.is_empty());
    *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
    engine.capture_rebind_tick();
    let back = active_input(&engine);
    engine.stop(None).await.unwrap();
    assert_eq!(back.as_deref(), Some("/dev/video4"));
}

/// An operator Start whose other camera was refused at its probe, and whose pick
/// then moves during the connect, fails naming both in discovery order, as refusing
/// both at their probes does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_start_left_with_no_camera_names_every_cause() {
    if !in_own_process(
        module_path!(),
        "an_operator_start_left_with_no_camera_names_every_cause",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let other = plug("7-1", "7", "3", "Z9Y8X7W6V5", false);
    let c = discovered(C, "7-1", &other);
    let engine = engine_with(&fixture, vec![a, c]);
    renumber_c();
    schedule(When::DuringConnect, renumber_a);
    let verdict = start(&engine, None).await;
    // A plain failed launch would drop the built graph without stopping its transport.
    assert_eq!(BUS.lock().as_ref().unwrap().transport_stops, 1);
    let inner = engine.inner.lock();
    assert_eq!(inner.state, StreamState::Idle);
    assert!(inner.session.is_none() && inner.assembling.is_none() && inner.retiring.is_none());
    drop(inner);
    let changed = |device: &str| CaptureCauseEntry {
        device: device.into(),
        cause: CaptureCause::SourceChanged,
    };
    assert_eq!(
        (verdict, opened_ports()),
        (
            Verdict::Unavailable(vec![changed(A), changed(C)]),
            vec![Some("5-1")]
        )
    );
}

/// The activation check on a session built with A alone, A moved since the build:
/// an operator Start fails `source-changed`; an internal rebuild stands by on black,
/// its standby begun, reporting no incoming codec, as a rebuild whose camera was
/// refused at its probe does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_activation_check_fails_an_operator_start_and_stands_an_internal_rebuild_by() {
    if !in_own_process(
        module_path!(),
        "the_activation_check_fails_an_operator_start_and_stands_an_internal_rebuild_by",
    ) {
        return;
    }
    let mut outcomes = Vec::new();
    for origin in [StartOrigin::Operator, StartOrigin::Internal] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let engine = engine_with(&fixture, vec![a]);
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let mut session = engine
            .build_session_with_origin(&params, AudioBackend::Alsa, origin)
            .expect("the build probes A");
        renumber_a();
        let verdict = match session.refuse_moved_cameras(origin, Some(A)) {
            Ok(()) => Ok(()),
            Err(EngineError::CaptureUnavailable { capture_causes, .. }) => Err(capture_causes),
            Err(other) => panic!("{other}"),
        };
        let standby = (
            session.active.clone(),
            session.cameras.lost(),
            session.standby_since.is_some(),
            session.active_encode().input_codec,
        );
        let _ = session.pipeline.set_state(gst::State::Null);
        drop(session);
        outcomes.push((format!("{origin:?}"), verdict, standby, opened_ports()));
    }
    let refused = vec![CaptureCauseEntry {
        device: A.into(),
        cause: CaptureCause::SourceChanged,
    }];
    let built = (A.to_string(), vec![], false, Some("h264".to_string()));
    let standby = (STANDBY_LEG_ID.to_string(), vec![A.to_string()], true, None);
    assert_eq!(
        outcomes,
        [
            ("Operator".into(), Err(refused), built, vec![Some("5-1")]),
            ("Internal".into(), Ok(()), standby, vec![Some("5-1")]),
        ]
    );
}

/// Where a launch refuses a camera that moved.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Refused {
    Never,
    AtProbe,
    /// Once the transport has connected.
    AtActivation,
}

/// The camera a suspended passthrough stream lost: listed before A, and not again until
/// [`rediscover`].
const L: &str = "/dev/video1";

/// All a launch leaves behind that decides what viewers see, now and as cameras return.
#[derive(Debug, Clone, PartialEq)]
struct Left {
    on_air: Option<String>,
    legs: Vec<String>,
    waiting: (Vec<String>, Vec<Option<CaptureCause>>),
    intent: (Option<ActiveIntent>, Option<String>),
    codec: Option<String>,
    standby: bool,
    bounds: (BitrateBounds, Option<BitrateBounds>),
    paced: Option<u32>,
    routes: (Vec<String>, Vec<String>),
    switch: (Vec<String>, Option<String>),
    lanes: Vec<(String, RecoveryLane)>,
    released: Vec<String>,
    notices: Vec<(bool, Option<CaptureCause>, String)>,
}

fn left(engine: &Engine, events: &mut Events) -> Left {
    let (on_air, waiting, codec) = (active_input(engine), waiting(engine), input_codec(engine));
    let notices = camera_notices(events);
    let paced = BUS.lock().as_ref().unwrap().paced;
    let inner = engine.inner.lock();
    let session = inner.session.as_ref().expect("a live session");
    let ctx = session.rebind.as_ref().expect("a rebind context");
    let mut tracked: Vec<String> = session
        .switch_engine
        .tracked_ids()
        .iter()
        .map(|id| id.to_string())
        .collect();
    tracked.sort();
    Left {
        on_air,
        legs: session.legs.iter().map(|leg| leg.id.clone()).collect(),
        waiting,
        intent: (session.cameras.home(), ctx.degraded_selected.clone()),
        codec,
        standby: session.standby_since.is_some(),
        bounds: (session.bounds.get(), session.standby_saved_bounds),
        paced,
        routes: (
            ctx.builds.keys().cloned().collect(),
            session.capture_targets.keys().cloned().collect(),
        ),
        switch: (tracked, session.switch_engine.active().map(str::to_owned)),
        lanes: ctx.lanes.clone().into_iter().collect(),
        released: ctx.last_self_release.keys().cloned().collect(),
        notices,
    }
}

/// How a launch ended: the causes it failed with, or what it left, the camera on air
/// once every camera is back and before the dwell, the ports that recovery opened, and
/// the camera on air after the dwell.
#[derive(Debug, Clone, PartialEq)]
enum Launched {
    Failed(Vec<CaptureCauseEntry>),
    Live {
        left: Box<Left>,
        first_back: Option<String>,
        reopened: Vec<Option<&'static str>>,
        after_dwell: Option<String>,
    },
}

/// Launch A (H.264) beside C (H.265), each refused where `refused` says. With `lost`,
/// the launch stands in for a passthrough stream that lost [`L`].
async fn launch_refusing(
    origin: StartOrigin,
    picked: Option<&str>,
    lost: bool,
    refused: [Refused; 2],
) -> Launched {
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let c = h265_camera();
    let mut cameras = vec![a, c];
    let engine = engine_with(&fixture, cameras.clone());
    let mut events = events_of(&engine);
    if lost {
        let camera = discovered(L, "8-1", &plug("8-1", "8", "2", "L0S7C4M3R4", false));
        let mut inner = engine.inner.lock();
        let rebuild = &mut inner.rebuild;
        rebuild.cameras = StreamCameras::default().passing_through(&camera, Vec::new());
        rebuild.cameras.set_picks(&[L]);
        rebuild.suspends_passthrough = true;
        drop(inner);
        cameras.push(camera);
    }
    let moves = [renumber_a as fn(), renumber_c].into_iter().zip(refused);
    let at = |stage| {
        moves
            .clone()
            .filter(move |(_, at)| *at == stage)
            .map(|(change, _)| change)
    };
    at(Refused::AtProbe).for_each(|change| change());
    let connected: Vec<fn()> = at(Refused::AtActivation).collect();
    BUS.lock().as_mut().unwrap().on_connect = Some(Box::new(move || {
        connected.iter().for_each(|change| change())
    }));
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = picked.map(str::to_string);
    let started = match origin {
        StartOrigin::Operator => engine.start(params).await,
        StartOrigin::Internal => {
            engine.inner.lock().change_in_flight = true;
            let rebuilt = engine.start_locked(params, origin, None).await;
            engine.inner.lock().change_in_flight = false;
            rebuilt
        }
    };
    match started {
        Ok(_) => {}
        Err(EngineError::CaptureUnavailable { capture_causes, .. }) => {
            return Launched::Failed(capture_causes);
        }
        Err(other) => panic!("{other}"),
    }
    let left = Box::new(left(&engine, &mut events));
    let clock = rebind_clock(&engine);
    let opened = opened_ports().len();
    rediscover(&engine, &cameras);
    engine.capture_rebind_tick();
    assert_eq!(waiting(&engine), (vec![], vec![]), "every camera is back");
    let first_back = active_input(&engine);
    let reopened = opened_ports()[opened..].to_vec();
    *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
    engine.capture_rebind_tick();
    let after_dwell = active_input(&engine);
    engine.retire_session();
    engine
        .teardown_bounded(Duration::from_secs(10))
        .await
        .expect("the stream ends");
    Launched::Live {
        left,
        first_back,
        reopened,
        after_dwell,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn internal_rebuild_uses_the_backup_without_a_selected_notice() {
    if !in_own_process(
        module_path!(),
        "internal_rebuild_uses_the_backup_without_a_selected_notice",
    ) {
        return;
    }
    let refused = [Refused::AtActivation, Refused::Never];
    let rebuilt = launch_refusing(StartOrigin::Internal, Some(A), false, refused).await;
    let Launched::Live { left, .. } = rebuilt else {
        panic!("the backup can play");
    };
    assert_eq!(left.on_air.as_deref(), Some(C));
    assert_eq!(left.notices.len(), 1);
    let (selected, cause, reason) = &left.notices[0];
    assert!(!selected);
    assert_eq!(*cause, Some(CaptureCause::SourceChanged));
    assert!(reason.contains(A));
}

/// Every launch of `origin` that refuses a camera ends, and recovers, as the one that
/// refuses the same cameras at their probes. Returns those all-at-probe launches.
async fn stage_never_shows(origin: StartOrigin, lost: &[bool]) -> Vec<(String, Launched)> {
    use Refused::{AtActivation, AtProbe, Never};
    let (mut outcomes, mut expected, mut references) = (Vec::new(), Vec::new(), Vec::new());
    for picked in [Some(A), None] {
        for &lost in lost {
            for stages in [
                vec![[AtProbe, Never], [AtActivation, Never]],
                vec![[Never, AtProbe], [Never, AtActivation]],
                vec![
                    [AtProbe, AtProbe],
                    [AtActivation, AtProbe],
                    [AtProbe, AtActivation],
                    [AtActivation, AtActivation],
                ],
            ] {
                let launch = |refused| launch_refusing(origin, picked, lost, refused);
                let reference = launch(stages[0]).await;
                let case = |refused| format!("{picked:?}, lost {lost}, [A, C] {refused:?}");
                references.push((case(stages[0]), reference.clone()));
                for &refused in &stages[1..] {
                    outcomes.push((case(refused), launch(refused).await));
                    expected.push((case(refused), reference.clone()));
                }
            }
        }
    }
    assert_eq!(outcomes, expected);
    references
}

/// An internal rebuild left without cameras stands by on black, and the first camera
/// back goes on air at once. Which one that is, and all else the rebuild leaves, must
/// not depend on where each camera was refused: the lost camera is last, the others in
/// discovery order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_internal_rebuild_recovers_alike_wherever_each_camera_was_refused() {
    if !in_own_process(
        module_path!(),
        "an_internal_rebuild_recovers_alike_wherever_each_camera_was_refused",
    ) {
        return;
    }
    let references = stage_never_shows(StartOrigin::Internal, &[false, true]).await;
    let black: Vec<_> = references
        .iter()
        .filter_map(|(case, launched)| match launched {
            Launched::Live {
                left, first_back, ..
            } if left.standby => Some((case, left, first_back)),
            _ => None,
        })
        .collect();
    assert_eq!(black.len(), 4, "{references:?}");
    for (case, left, first_back) in black {
        let mut order = vec![A.to_string(), C.to_string()];
        order.extend(case.contains("lost true").then(|| L.to_string()));
        assert_eq!(
            (&left.waiting.0, first_back.as_deref()),
            (&order, Some(A)),
            "{case}"
        );
        assert_eq!(left.paced, Some(left.bounds.0.max_kbps), "{case}");
    }
}

/// An operator's Start fails with no camera or with its own pick refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_start_ends_alike_wherever_each_camera_was_refused() {
    if !in_own_process(
        module_path!(),
        "an_operator_start_ends_alike_wherever_each_camera_was_refused",
    ) {
        return;
    }
    let references = stage_never_shows(StartOrigin::Operator, &[false]).await;
    let failed = references
        .iter()
        .filter(|(_, launched)| matches!(launched, Launched::Failed(_)));
    assert_eq!(failed.count(), 3, "{references:?}");
}

/// A live stream rebuilt by an internal transition: C has moved when its leg is probed,
/// A moves while the transport connects. The stream stands by on black; once discovery
/// lists both again A is the first back on air, and stays there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_that_loses_both_cameras_comes_back_on_the_first() {
    if !in_own_process(
        module_path!(),
        "a_rebuild_that_loses_both_cameras_comes_back_on_the_first",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let cameras = [bench(fixture.root()), h265_camera()];
    let engine = Arc::new(engine_with(&fixture, cameras.to_vec()));
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine.start(params).await.expect("the Start streams A");
    let (ended, end) = tokio::sync::oneshot::channel();
    let (resume, held) = std::sync::mpsc::channel();
    *engine.recovery_clear_barrier.lock() = Some((ended, held));
    renumber_c();
    schedule(When::DuringConnect, renumber_a);
    {
        let mut inner = engine.inner.lock();
        let params = inner.current_params.clone().unwrap();
        Engine::request_internal_transition(&mut inner, TransitionKind::Adapt, params);
    }
    assert!(engine.internal_transition_tick(&tokio::runtime::Handle::current()));
    tokio::time::timeout(Duration::from_secs(30), end)
        .await
        .expect("the rebuild ends")
        .unwrap();
    resume.send(()).unwrap();
    let rebuilt = (
        active_input(&engine),
        waiting(&engine),
        input_codec(&engine),
    );
    let clock = rebind_clock(&engine);
    rediscover(&engine, &cameras);
    engine.capture_rebind_tick();
    let first_back = (active_input(&engine), waiting(&engine).0);
    *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
    engine.capture_rebind_tick();
    let after_dwell = active_input(&engine);
    engine.stop(None).await.expect("the stream stops");
    let moved = vec![Some(CaptureCause::SourceChanged); 2];
    assert_eq!(
        (rebuilt, first_back, after_dwell),
        (
            (
                Some(STANDBY_LEG_ID.to_string()),
                (vec![A.to_string(), C.to_string()], moved),
                None
            ),
            (Some(A.to_string()), vec![]),
            Some(A.to_string()),
        )
    );
}

/// Every event published so far, without what differs from run to run: sequence
/// numbers, attempts and durations, each random stream ID made its order of first
/// appearance, and each frame count only whether it was reported. A stream goes live
/// with the count its encoder has reached, which races the first picture.
fn published(events: &mut Events) -> Vec<serde_json::Value> {
    fn settle(value: &mut serde_json::Value, streams: &mut Vec<serde_json::Value>) {
        let Some(fields) = value.as_object_mut() else {
            return;
        };
        let per_run = ["seq", "attempt_id", "live_ms", "standby_since_ms"];
        fields.retain(|name, _| !per_run.contains(&name.as_str()));
        for (name, value) in fields {
            if name == "stream_id" {
                let seen = streams.iter().position(|id| id == value);
                let nth = seen.unwrap_or_else(|| {
                    streams.push(value.clone());
                    streams.len() - 1
                });
                *value = nth.into();
            }
            if name == "frames_emitted" {
                *value = value.is_u64().into();
            }
            settle(value, streams);
        }
    }
    let mut streams = Vec::new();
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| {
            let mut event = serde_json::to_value(&event.params).unwrap();
            settle(&mut event, &mut streams);
            event
        })
        .collect()
}

/// A launch that fails because its only camera moved says and publishes the same, and
/// leaves the same engine, whether its probe refused the camera, before any graph
/// existed, or its last check did, with a built graph to take down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_that_fails_for_its_camera_ends_alike_at_either_check() {
    if !in_own_process(
        module_path!(),
        "a_launch_that_fails_for_its_camera_ends_alike_at_either_check",
    ) {
        return;
    }
    for (origin, passthrough) in [
        (StartOrigin::Operator, None),
        (StartOrigin::Operator, Some("on")),
        (StartOrigin::Internal, Some("on")),
    ] {
        let mut ends = Vec::new();
        for when in [When::BeforeStart, When::DuringConnect] {
            let fixture = Fixture::new();
            let engine = engine_with(&fixture, vec![bench(fixture.root())]);
            let mut events = events_of(&engine);
            schedule(when, renumber_a);
            let mut params = uvc_start(&dual_codec_device(), "fixed", passthrough);
            params.input_id = Some(A.into());
            let failed = match origin {
                StartOrigin::Operator => engine.start(params).await,
                StartOrigin::Internal => engine.start_locked(params, origin, None).await,
            };
            let failed = failed.expect_err("A is gone").to_string();
            engine
                .teardown_bounded(Duration::from_secs(10))
                .await
                .expect("the failed graph is released");
            let state = engine.inner.lock().state;
            ends.push((failed, state, published(&mut events)));
        }
        assert_eq!(ends[1], ends[0], "{origin:?}, passthrough {passthrough:?}");
    }
}

/// An Apply whose camera moved, and the rollback that needs the same camera, end the
/// same whichever check refused the new stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_whose_camera_moved_ends_alike_at_either_check() {
    if !in_own_process(
        module_path!(),
        "an_apply_whose_camera_moved_ends_alike_at_either_check",
    ) {
        return;
    }
    let mut ends = Vec::new();
    for when in [When::BeforeStart, When::DuringConnect] {
        let fixture = Fixture::new();
        let engine = engine_with(&fixture, vec![bench(fixture.root())]);
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        params.input_id = Some(A.into());
        let started = engine.start(params.clone()).await;
        started.expect("the Start streams A");
        engine.force_known_good(params);
        let mut events = events_of(&engine);
        schedule(when, renumber_a);
        let apply = serde_json::json!({"resolution": "1920x1080"});
        let result = engine
            .change_config(serde_json::from_value(apply).unwrap())
            .await
            .map(|result| (result.phase, result.reason))
            .map_err(|error| error.to_string());
        engine
            .teardown_bounded(Duration::from_secs(10))
            .await
            .expect("every graph is released");
        let (state, live) = {
            let inner = engine.inner.lock();
            (inner.state, inner.session.is_some())
        };
        ends.push((result, state, live, published(&mut events)));
    }
    assert_eq!(ends[1], ends[0]);
}

/// Discovery's records are read once more before the program plays, then not kept for
/// the stream's whole life.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_stream_keeps_no_discovery_snapshot() {
    if !in_own_process(module_path!(), "a_live_stream_keeps_no_discovery_snapshot") {
        return;
    }
    let mut kept = Vec::new();
    for change in [None, Some(renumber_a as fn())] {
        let fixture = Fixture::new();
        let a = bench(fixture.root());
        let engine = engine_with(&fixture, vec![a, h265_camera()]);
        if let Some(change) = change {
            schedule(When::DuringConnect, change);
        }
        let mut params = uvc_start(&dual_codec_device(), "fixed", None);
        // Only Auto may proceed on C when A moves during the connect.
        params.input_id = change.is_none().then(|| A.into());
        engine.start(params).await.expect("the Start goes live");
        let expected = if change.is_some() { C } else { A };
        assert_eq!(active_input(&engine).as_deref(), Some(expected));
        {
            let inner = engine.inner.lock();
            let ctx = inner.session.as_ref().unwrap().rebind.as_ref().unwrap();
            kept.push((change.is_some(), ctx.cameras.len()));
        }
        engine.stop(None).await.expect("the stream stops");
    }
    assert_eq!(kept, [(false, 0), (true, 0)]);
}

/// The root the tests above override is, in production, the one whose `sys` is the live
/// `/sys`: any other would refuse every verified camera as `source-changed`.
#[test]
fn production_checks_cameras_against_the_live_sys() {
    let sys = crate::engine::capture::resolve::sysfs_root().join("sys");
    assert_eq!(sys, Path::new("/sys"));
}

/// A Start of A alone, then its read fails: the stream stands by on black.
async fn standing_by(fixture: &Fixture) -> Engine {
    let a = bench(fixture.root());
    let engine = engine_with(fixture, vec![a]);
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine.start(params).await.expect("the Start streams A");
    assert_eq!(opened_ports(), [Some("5-1"), Some("5-1")]);
    let source = {
        let inner = engine.inner.lock();
        let pipeline = &inner.session.as_ref().unwrap().pipeline;
        pipeline
            .by_name(&capture_leg_element_name(A, 0))
            .expect("A's source")
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.upcast_ref()), "read failed");
    assert_eq!(active_input(&engine).as_deref(), Some(STANDBY_LEG_ID));
    engine
}

/// The recovery pass that tries a lost camera again. A pass skips a camera whose old leg
/// still has a frame on its way out, and how many do is up to the machine.
pub(super) fn recovery_pass(engine: &Engine) {
    let retiring = || {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().expect("a live session");
        let removals = &session.picture.removals;
        session.cameras.lost().iter().any(|id| removals.holds(id))
    };
    engine.capture_rebind_tick();
    while retiring() {
        engine.capture_rebind_tick();
    }
}

async fn silent_reopen(backup: bool) {
    let fixture = Fixture::new();
    let mut cameras = vec![bench(fixture.root())];
    if backup {
        cameras.push(h265_camera());
    }
    let engine = engine_with(&fixture, cameras);
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine.start(params).await.unwrap();
    let name = capture_leg_element_name(A, 0);
    let pipeline = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .clone();
    let source = pipeline.by_name(&name).unwrap();
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.upcast_ref()), "read failed");
    let fallback = if backup { C } else { STANDBY_LEG_ID };
    assert_eq!(active_input(&engine).as_deref(), Some(fallback));
    let mut events = events_of(&engine);
    let clock = rebind_clock(&engine);
    let probe = opened_ports().len();
    on_close(probe, || {
        BUS.lock().as_mut().unwrap().silence_next_decoder = true;
    });
    let began = Instant::now();
    recovery_pass(&engine);
    assert!(began.elapsed() < Duration::from_secs(3));
    assert_eq!(opened_ports()[probe..], [Some("5-1"); 2]);
    let refused = left(&engine, &mut events);
    let removed = pipeline.by_name(&name).is_none();
    // The following open is healthy. It must still be a retry, not a promotion
    // of the silent leg after the original dwell.
    *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
    engine.capture_rebind_tick();
    let recovered = (active_input(&engine), waiting(&engine).0);
    let codec = input_codec(&engine);
    *clock.lock() += Duration::from_millis(REPROMOTE_DWELL_MS);
    engine.capture_rebind_tick();
    let promoted = (active_input(&engine), input_codec(&engine));
    engine.stop(None).await.unwrap();
    assert_eq!(
        refused.waiting,
        (vec![A.into()], vec![Some(CaptureCause::NoSignal)])
    );
    assert!(removed);
    assert_eq!(refused.on_air.as_deref(), Some(fallback));
    assert_eq!(refused.codec.as_deref(), backup.then_some("h265"));
    assert_eq!(refused.lanes[0].1.fast_attempts, 1);
    assert_eq!(refused.notices.len(), 1);
    assert_eq!(refused.notices[0].1, Some(CaptureCause::NoSignal));
    assert_eq!(recovered.0.as_deref(), Some(if backup { C } else { A }));
    assert_eq!(codec.as_deref(), Some(if backup { "h265" } else { "h264" }));
    assert!(recovered.1.is_empty());
    assert_eq!(promoted, (Some(A.into()), Some("h264".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_second_open_keeps_standby() {
    if in_own_process(module_path!(), "silent_second_open_keeps_standby") {
        silent_reopen(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_second_open_keeps_the_healthy_backup() {
    if in_own_process(
        module_path!(),
        "silent_second_open_keeps_the_healthy_backup",
    ) {
        silent_reopen(true).await;
    }
}

/// A rejoin probes the returned camera, then activates it in the live graph. A twin
/// arriving after the probe is never opened; A changed, or gone from the bus, after
/// the probe's checks leaves the stream on standby, waiting for A, with no camera
/// reported as back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejoin_brings_back_the_probed_camera_or_keeps_standby() {
    if !in_own_process(
        module_path!(),
        "a_rejoin_brings_back_the_probed_camera_or_keeps_standby",
    ) {
        return;
    }
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    let back = || (Some(A.to_string()), (vec![], vec![]));
    let standby = |cause| {
        let waiting = (vec![A.to_string()], vec![Some(cause)]);
        (Some(STANDBY_LEG_ID.to_string()), waiting)
    };
    let cases: [(&str, fn(), _, _); 3] = [
        (
            "twin after the probe",
            plug_twin_first,
            back(),
            vec![Some("5-1"); 2],
        ),
        (
            "A moved before activation",
            move_a,
            standby(CaptureCause::SourceChanged),
            vec![Some("5-1")],
        ),
        (
            "A gone from the bus before activation",
            a_leaves_the_bus,
            standby(CaptureCause::NegotiationFailed),
            vec![Some("5-1"), None],
        ),
    ];
    for (case, change, state, opened) in cases {
        let fixture = Fixture::new();
        let engine = standing_by(&fixture).await;
        if case.starts_with("twin") {
            on_close(2, change);
        } else {
            on_build(3, change);
        }
        recovery_pass(&engine);
        let after = (active_input(&engine), waiting(&engine));
        let stopped = engine.stop(None).await.map(drop).map_err(|e| e.to_string());
        outcomes.push((case, after, opened_ports()[2..].to_vec(), stopped));
        expected.push((case, state, opened, Ok(())));
    }
    assert_eq!(outcomes, expected);
}

/// A camera that moved is refused before its rejoin's probe or, when it moves after the
/// probe, before its leg is activated: the stream is left the same, waiting alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejoin_refused_at_either_check_leaves_the_stream_alike() {
    if !in_own_process(
        module_path!(),
        "a_rejoin_refused_at_either_check_leaves_the_stream_alike",
    ) {
        return;
    }
    let mut outcomes = Vec::new();
    for at_activation in [false, true] {
        let fixture = Fixture::new();
        let engine = standing_by(&fixture).await;
        let mut events = events_of(&engine);
        if at_activation {
            on_build(3, renumber_a);
        } else {
            renumber_a();
        }
        recovery_pass(&engine);
        outcomes.push(left(&engine, &mut events));
        assert_eq!(opened_ports().len(), if at_activation { 3 } else { 2 });
        engine.stop(None).await.expect("the stream stops");
    }
    assert_eq!(outcomes[1], outcomes[0]);
    let lane = RecoveryLane {
        fast_attempts: 1,
        ..RecoveryLane::default()
    };
    assert_eq!(outcomes[0].lanes, [(A.to_string(), lane)]);
}

/// A re-enumerated at a new address while the stream stood by, alone or with its twin
/// listed first: the stale record opens nothing and waits as `source-changed`, and the
/// fresh record discovery lists rejoins A at its new address, never the twin. Alone,
/// A's serial is still unique, so `serial:` would have followed it; a verified record
/// waits for discovery instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejoin_after_re_enumeration_follows_discoverys_fresh_record() {
    if !in_own_process(
        module_path!(),
        "a_rejoin_after_re_enumeration_follows_discoverys_fresh_record",
    ) {
        return;
    }
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    let cases: [(&str, fn()); 2] = [("alone", renumber_a), ("twin listed first", move_a)];
    for (case, change) in cases {
        let fixture = Fixture::new();
        let engine = standing_by(&fixture).await;
        change();
        recovery_pass(&engine);
        let stale = (waiting(&engine), opened_ports().len());
        let fresh = discovered(A, "5-1", &root().join("sys/devices/usb5/5-1/5-1:1.0"));
        *engine.device_registry_guard() = registry_with_devices(vec![fresh]);
        engine.capture_rebind_tick();
        let after = (active_input(&engine), waiting(&engine).0);
        engine.stop(None).await.expect("the stream stops");
        let opened = (opened_ports()[2..].to_vec(), selectors()[2..].to_vec());
        outcomes.push((case, stale, after, opened));
        let changed = (vec![A.to_string()], vec![Some(CaptureCause::SourceChanged)]);
        let at_new_address = (vec![Some("5-1"); 2], vec![Some("bus:5:8".to_string()); 2]);
        expected.push((
            case,
            (changed, 2),
            (Some(A.to_string()), vec![]),
            at_new_address,
        ));
    }
    assert_eq!(outcomes, expected);
}

async fn camera_size(engine: &Engine, id: &str) -> (i32, i32) {
    let pad = {
        let inner = engine.inner.lock();
        let legs = &inner.session.as_ref().unwrap().legs;
        let leg = legs
            .iter()
            .find(|leg| leg.is_capture && leg.id == id)
            .unwrap();
        leg.elements[0].static_pad("src").unwrap()
    };
    // An unpinned Start can return before the camera has negotiated.
    let caps = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(caps) = pad.current_caps() {
                break caps;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the camera negotiated");
    assert!(caps.is_fixed(), "{caps}");
    let row = caps.structure(0).unwrap();
    assert_eq!(row.name(), "video/x-h264");
    assert_eq!(
        row.get::<gst::Fraction>("framerate").unwrap(),
        gst::Fraction::new(30, 1)
    );
    (row.get("width").unwrap(), row.get("height").unwrap())
}

/// Reject only the candidate dial, after its probe and before its live open.
async fn change_on_a(
    engine: &Engine,
    apply: serde_json::Value,
    phase: cerastream_ipc::messages::ConfigChangePhase,
) {
    use cerastream_ipc::messages::ConfigChangePhase::Reverted;

    let stream = engine.inner.lock().current_stream().unwrap();
    let before = {
        let inner = engine.inner.lock();
        inner.session.as_ref().unwrap().encode_resolution.clone()
    };
    let source = camera_size(engine, A).await;
    if phase == Reverted {
        let mut bus = BUS.lock();
        let bus = bus.as_mut().unwrap();
        bus.fail_next_connect = true;
        bus.on_connect = Some(Box::new(|| {
            assert_eq!(
                opened_ports().iter().filter(|p| **p == Some("5-1")).count(),
                3
            );
        }));
    }
    let result = engine
        .change_config(serde_json::from_value(apply.clone()).unwrap())
        .await
        .expect("the Apply runs");
    assert!(!BUS.lock().as_ref().unwrap().fail_next_connect);
    assert_eq!(
        (result.phase, result.state),
        (phase, StreamState::Streaming),
        "{apply}: {result:?}, selectors {:?}",
        selectors()
    );
    assert_eq!(engine.inner.lock().current_stream(), Some(stream));
    if phase == Reverted {
        assert_eq!(camera_size(engine, A).await, source);
        recorded_camera::check_program(engine, &before, 30);
    } else if apply.get("resolution").is_some() {
        assert_eq!(camera_size(engine, A).await, (1920, 1080));
        recorded_camera::check_program(engine, "1280x720", 30);
    }
}

/// Both the replacement and rollback must open A, not the first-listed twin
/// that arrives between the final probe and activation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_rollback_reopens_the_probed_camera_when_its_twin_arrives() {
    use cerastream_ipc::messages::ConfigChangePhase::{Applied, Reverted};

    if !in_own_process(
        module_path!(),
        "an_apply_rollback_reopens_the_probed_camera_when_its_twin_arrives",
    ) {
        return;
    }
    for (phase, probe, opens) in [(Reverted, 3, 5), (Applied, 2, 4)] {
        let fixture = Fixture::new();
        let engine = number_taken::streaming(&fixture, None, false).await;
        on_close(probe, plug_twin_first);
        let apply = serde_json::json!({"resolution": "1280x720"});
        change_on_a(&engine, apply, phase).await;
        assert_eq!(BUS.lock().as_ref().unwrap().units[0].port, "6-1");
        assert_eq!(number_taken::on_air(&engine), (A.into(), "5-1".into()));
        engine.stop(None).await.expect("the stream stops");
        assert_eq!(
            opened_ports(),
            vec![Some("5-1"); opens],
            "{phase:?}, selectors {:?}",
            selectors()
        );
    }
}

/// An idle preview opens the camera its record names, or nothing: never another unit
/// at a recycled address, never the first one listed.
#[test]
fn an_idle_preview_opens_its_own_camera_or_nothing() {
    if !in_own_process(
        module_path!(),
        "an_idle_preview_opens_its_own_camera_or_nothing",
    ) {
        return;
    }
    fn recycled() {
        unplug_a();
        plug("5-2", "5", "4", SERIAL, true);
    }
    fn unplugged() {
        unplug_a();
        plug("7-1", "7", "3", "Z9Y8X7W6V5", true);
    }
    fn stays() {}
    let refused = || {
        (
            format!("{:?}", PreviewSourceFailure::SourceUnavailable),
            vec![],
        )
    };
    let cases: [(&str, fn(), _); 4] = [
        ("fresh", stays, ("built".to_string(), vec![Some("5-1")])),
        ("re-enumerated at a new address", move_a, refused()),
        ("address recycled by the twin", recycled, refused()),
        (
            "unplugged, another camera listed first",
            unplugged,
            refused(),
        ),
    ];
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for (case, change, outcome) in cases {
        let root = tempfile::tempdir().unwrap();
        let a = bench(root.path());
        let registry = std::sync::Mutex::new(registry_with_devices(vec![a]));
        change();
        let (publisher, _) = tokio::sync::broadcast::channel(16);
        let plan = PlatformPlan::new(HardwareKind::Generic);
        let verdict = match build_idle_preview_pipeline(
            &registry,
            plan,
            &publisher,
            A,
            &Overrides::default(),
            None,
        ) {
            IdleBuildOutcome::Built(pipeline, _) => {
                assert!(pipeline.stop_bounded(Duration::from_secs(5)));
                "built".to_string()
            }
            IdleBuildOutcome::CleanupRequired(pipeline, failure) => {
                assert!(pipeline.stop_bounded(Duration::from_secs(5)));
                format!("{failure:?} after an open")
            }
            IdleBuildOutcome::Failed(failure) => format!("{failure:?}"),
        };
        outcomes.push((case, (verdict, opened_ports())));
        expected.push((case, outcome));
    }
    assert_eq!(outcomes, expected);
}

/// A pass brings a lost camera back, and only that one: not the camera that has its number,
/// nor its twin. It keeps its route, so it comes back from the next loss too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_lost_camera_comes_back_beside_another_that_fits() {
    if !in_own_process(
        module_path!(),
        "only_the_lost_camera_comes_back_beside_another_that_fits",
    ) {
        return;
    }
    const RENUMBERED: &str = "/dev/video5";
    let serial = || Some("UVC_Camera_video2".to_string());
    for (case, back_as, other_as) in [
        ("another camera has its number", RENUMBERED, A),
        ("its twin is plugged in", A, RENUMBERED),
    ] {
        let fixture = Fixture::new();
        let engine = standing_by(&fixture).await;
        let twin = back_as == A;
        let usb = if twin { SERIAL } else { "K1L2M3N4O5" };
        let back = DiscoveredDevice {
            serial: serial(),
            ..discovered(back_as, "5-1", &root().join("sys/devices/usb5/5-1/5-1:1.0"))
        };
        let other = DiscoveredDevice {
            serial: serial().filter(|_| twin),
            ..discovered(other_as, "8-1", &plug("8-1", "8", "6", usb, true))
        };
        *engine.device_registry_guard() = registry_with_devices(vec![other, back]);
        let _clock = rebind_clock(&engine);
        for loss in 1..=2 {
            let opens = opened_ports().len();
            recovery_pass(&engine);
            assert_eq!(
                (
                    &opened_ports()[opens..],
                    active_input(&engine).as_deref(),
                    waiting(&engine).0
                ),
                (&[Some("5-1"); 2][..], Some(back_as), vec![]),
                "{case}, loss {loss}"
            );
            let source = {
                let inner = engine.inner.lock();
                let session = inner.session.as_ref().unwrap();
                let leg = session.legs.iter().find(|leg| leg.id == back_as).unwrap();
                leg.elements[0].clone()
            };
            CaptureErrorRouter::live(Arc::clone(&engine.inner))
                .route(Some(source.upcast_ref()), "read failed");
        }
        engine.stop(None).await.expect("the stream stops");
    }
}

/// A stream whose operator picked A, with all its `cameras` lost at once. Discovery has them back
/// once the engine has closed all of them.
async fn all_lost(fixture: &Fixture, cameras: &[DiscoveredDevice]) -> Engine {
    let engine = engine_with(fixture, cameras.to_vec());
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine.start(params).await.expect("the Start streams A");
    for camera in cameras {
        lose(&engine, &camera.id);
    }
    back_once_closed(&engine, cameras.to_vec());
    assert_eq!(waiting(&engine).0.len(), cameras.len());
    engine
}

/// The engine closes the cameras it lost, whichever ends first, and only then discovery has `cameras`.
fn back_once_closed(engine: &Engine, cameras: Vec<DiscoveredDevice>) {
    *engine.device_registry_guard() = registry_with_devices(vec![]);
    recovery_pass(engine);
    *engine.device_registry_guard() = registry_with_devices(cameras);
}

/// A and the spare C, both lost at once.
async fn both_lost(fixture: &Fixture) -> (Engine, [DiscoveredDevice; 2]) {
    let a = bench(fixture.root());
    let c = discovered(C, "7-1", &plug("7-1", "7", "3", "Z9Y8X7W6V5", false));
    let cameras = [a, c];
    (all_lost(fixture, &cameras).await, cameras)
}

fn lose(engine: &Engine, id: &str) {
    let source = {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let leg = session.legs.iter().find(|leg| leg.id == id).unwrap();
        leg.elements[0].clone()
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.upcast_ref()), "read failed");
}

fn live_cameras(engine: &Engine) -> Vec<String> {
    let inner = engine.inner.lock();
    let legs = &inner.session.as_ref().expect("a live session").legs;
    let cameras = legs.iter().filter(|leg| leg.is_capture);
    cameras.map(|leg| leg.id.clone()).collect()
}

/// The stream stands in for a layout of `first` and `second`, which it goes back to later.
fn store_layout(engine: &Engine, first: &str, second: &str) {
    let layout = serde_json::json!({"secondary_input_id": second, "layout": "pip-top-right"});
    let mut inner = engine.inner.lock();
    let intended = inner.intent.intended.as_mut();
    let intended = intended.expect("the stream's request");
    intended.input_id = Some(first.into());
    intended.composition = Some(serde_json::from_value(layout).unwrap());
}

fn stored_second(engine: &Engine) -> String {
    let intended = engine.inner.lock().intent.intended.clone().unwrap();
    intended.composition.unwrap().secondary_input_id
}

/// `camera`, still on its port, as discovery lists it under the number of `id`.
fn numbered(camera: &DiscoveredDevice, id: &str) -> DiscoveredDevice {
    let port = camera.physical_group_id.as_deref().unwrap();
    let port = port.trim_start_matches("usb:");
    let usb = format!("sys/devices/usb{}/{port}/{port}:1.0", &port[..1]);
    DiscoveredDevice {
        serial: camera.serial.clone(),
        ..discovered(id, port, &root().join(usb))
    }
}

/// A returns on the number of C, which is lost too. It is A all the same, whether C opens
/// under its new number or not, and whether a new camera got A's number or not. C keeps its
/// place in the line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_camera_on_the_number_of_another_lost_one_comes_back() {
    if !in_own_process(
        module_path!(),
        "a_lost_camera_on_the_number_of_another_lost_one_comes_back",
    ) {
        return;
    }
    const RENUMBERED: &str = "/dev/video5";
    for (case, c_opens, new_camera) in [
        ("C does not open", false, false),
        ("C does not open, a new camera has A's number", false, true),
        ("C opens, a new camera has A's number", true, true),
        ("C opens", true, false),
    ] {
        let fixture = Fixture::new();
        let (engine, [a, c]) = both_lost(&fixture).await;
        let mut listed = vec![numbered(&a, C), numbered(&c, RENUMBERED)];
        if new_camera {
            let port = plug("8-1", "8", "6", "K1L2M3N4O5", true);
            listed.push(DiscoveredDevice {
                serial: Some("UVC_Camera_new".into()),
                ..discovered(A, "8-1", &port)
            });
        }
        if !c_opens {
            a_on_the_bus(|units| units.retain(|unit| unit.port != "7-1"));
        }
        *engine.device_registry_guard() = registry_with_devices(listed);
        let clock = rebind_clock(&engine);
        let opens = opened_ports().len();
        for _ in 0..12 {
            recovery_pass(&engine);
            *clock.lock() += Duration::from_secs(35);
        }
        assert_eq!(active_input(&engine).as_deref(), Some(C), "{case}");
        let opened = opened_ports()[opens..].to_vec();
        assert!(!opened.contains(&Some("8-1")), "{case}: {opened:?}");
        assert_eq!(waiting(&engine).0.len(), usize::from(!c_opens), "{case}");
        if !c_opens {
            plug("7-1", "7", "3", "Z9Y8X7W6V5", false);
            recovery_pass(&engine);
            assert!(waiting(&engine).0.is_empty(), "{case}: C is ready now");
        }
        assert_eq!(live_cameras(&engine), [C, RENUMBERED], "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// The backup is lost before the pick, and both are back at once. The pick is on air at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pick_is_opened_before_a_backup_that_was_lost_first() {
    if !in_own_process(
        module_path!(),
        "the_pick_is_opened_before_a_backup_that_was_lost_first",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let c = discovered(C, "7-1", &plug("7-1", "7", "3", "Z9Y8X7W6V5", false));
    let cameras = [c, a];
    let engine = all_lost(&fixture, &cameras).await;
    let opens = opened_ports().len();
    recovery_pass(&engine);
    assert_eq!(active_input(&engine).as_deref(), Some(A));
    assert_eq!(opened_ports()[opens], Some("5-1"));
    assert_eq!(live_cameras(&engine), [A, C]);
    engine.stop(None).await.expect("the stream stops");
}

/// Two cameras return with their numbers swapped. Neither waits for the other, and each is
/// still the camera it was: A stays on air, now and after the next loss.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_lost_cameras_that_swapped_numbers_both_come_back() {
    if !in_own_process(
        module_path!(),
        "two_lost_cameras_that_swapped_numbers_both_come_back",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let (engine, [a, c]) = both_lost(&fixture).await;
    let listed = vec![numbered(&c, A), numbered(&a, C)];
    *engine.device_registry_guard() = registry_with_devices(listed.clone());
    let clock = rebind_clock(&engine);
    for round in 1..=2 {
        for pass in 1..=4 {
            recovery_pass(&engine);
            let on_air = active_input(&engine);
            assert_eq!(on_air.as_deref(), Some(C), "round {round}, pass {pass}");
            assert!(waiting(&engine).0.is_empty(), "round {round}, pass {pass}");
            *clock.lock() += Duration::from_secs(5);
        }
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        let ctx = session.rebind.as_ref().unwrap();
        for (id, camera) in [(C, &a), (A, &c)] {
            let own = cerastream_core::sources::stable_identity(camera);
            assert_eq!(session.cameras.identity(id), own, "{id}");
            let selected = ctx.builds[id].leg_build().selected == Some(id);
            assert_eq!(selected, id == C, "the operator picked A, not {id}");
        }
        drop(inner);
        if round == 1 {
            for id in [C, A] {
                lose(&engine, id);
            }
            back_once_closed(&engine, listed.clone());
        }
    }
    engine.stop(None).await.expect("the stream stops");
}

/// The stream stands in for a layout whose second camera is C, stored by its number. A has
/// that number now, and the layout goes on with C and not with A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_layout_keeps_its_second_camera_when_another_gets_its_number() {
    if !in_own_process(
        module_path!(),
        "a_stored_layout_keeps_its_second_camera_when_another_gets_its_number",
    ) {
        return;
    }
    const RENUMBERED: &str = "/dev/video5";
    let fixture = Fixture::new();
    let (engine, [a, c]) = both_lost(&fixture).await;
    store_layout(&engine, A, C);
    let listed = vec![numbered(&a, C), numbered(&c, RENUMBERED)];
    *engine.device_registry_guard() = registry_with_devices(listed);
    let _clock = rebind_clock(&engine);
    for _ in 0..2 {
        recovery_pass(&engine);
    }
    assert!(waiting(&engine).0.is_empty(), "{:?}", waiting(&engine).0);
    assert_eq!(stored_second(&engine), RENUMBERED);
    engine.stop(None).await.expect("the stream stops");
}

/// The first camera of a stored layout is gone, and the stream shows the second one, A,
/// alone. A and the spare C are lost, and only one of them opens again. That one goes on air
/// under whatever number it has, and the layout goes on naming A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_that_stands_in_for_a_layout_shows_the_camera_that_opens() {
    if !in_own_process(
        module_path!(),
        "a_stream_that_stands_in_for_a_layout_shows_the_camera_that_opens",
    ) {
        return;
    }
    const GONE: &str = "/dev/video9";
    const RENUMBERED: &str = "/dev/video5";
    for (case, a_is, c_is, a_opens, new_camera) in [
        (
            "C has A's number, A does not open",
            RENUMBERED,
            A,
            false,
            false,
        ),
        (
            "A has C's number, C does not open",
            C,
            RENUMBERED,
            true,
            false,
        ),
        (
            "the same, a new camera has A's number",
            C,
            RENUMBERED,
            true,
            true,
        ),
    ] {
        let fixture = Fixture::new();
        let (engine, [a, c]) = both_lost(&fixture).await;
        store_layout(&engine, GONE, A);
        let mut listed = vec![numbered(&a, a_is), numbered(&c, c_is)];
        if new_camera {
            let port = plug("8-1", "8", "6", "K1L2M3N4O5", true);
            listed.push(DiscoveredDevice {
                serial: Some("UVC_Camera_new".into()),
                ..discovered(A, "8-1", &port)
            });
        }
        let silent = if a_opens { "7-1" } else { "5-1" };
        a_on_the_bus(|units| units.retain(|unit| unit.port != silent));
        *engine.device_registry_guard() = registry_with_devices(listed);
        let clock = rebind_clock(&engine);
        let opens = opened_ports().len();
        for _ in 0..12 {
            recovery_pass(&engine);
            *clock.lock() += Duration::from_secs(35);
        }
        let (on_air, camera) = if a_opens { (a_is, &a) } else { (c_is, &c) };
        assert_eq!(active_input(&engine).as_deref(), Some(on_air), "{case}");
        assert_eq!(live_cameras(&engine), [on_air], "{case}");
        let identity = {
            let inner = engine.inner.lock();
            inner.session.as_ref().unwrap().cameras.identity(on_air)
        };
        let own = cerastream_core::sources::stable_identity(camera);
        assert_eq!(identity, own, "{case}");
        let opened = opened_ports()[opens..].to_vec();
        assert!(!opened.contains(&Some("8-1")), "{case}: {opened:?}");
        let still_away = waiting(&engine).0;
        assert_eq!(still_away.len(), 1, "{case}: {still_away:?}");
        let second = if a_opens { a_is } else { &still_away[0] };
        assert_eq!(stored_second(&engine), second, "{case}");
        engine.stop(None).await.expect("the stream stops");
    }
}

/// Twins have one identity, and here both lost their numbers to other cameras. They still
/// are two cameras that wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_twins_whose_numbers_are_taken_both_come_back() {
    if !in_own_process(
        module_path!(),
        "lost_twins_whose_numbers_are_taken_both_come_back",
    ) {
        return;
    }
    const D: &str = "/dev/video4";
    const E: &str = "/dev/video5";
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let twin = DiscoveredDevice {
        serial: a.serial.clone(),
        ..discovered(C, "6-1", &plug("6-1", "6", "9", SERIAL, false))
    };
    let d = discovered(D, "7-1", &plug("7-1", "7", "3", "Z9Y8X7W6V5", false));
    let e = discovered(E, "8-1", &plug("8-1", "8", "6", "K1L2M3N4O5", false));
    let cameras = [a, twin, d, e];
    let engine = all_lost(&fixture, &cameras).await;
    let [a, twin, d, e] = &cameras;
    let listed = [(d, A), (e, C), (a, D), (twin, E)];
    let listed = listed.map(|(camera, id)| numbered(camera, id));
    *engine.device_registry_guard() = registry_with_devices(listed.to_vec());
    let _clock = rebind_clock(&engine);
    for _ in 0..3 {
        recovery_pass(&engine);
    }
    assert!(waiting(&engine).0.is_empty(), "{:?}", waiting(&engine).0);
    let mut live = live_cameras(&engine);
    live.sort();
    assert_eq!(live, [A, C, D, E]);
    engine.stop(None).await.expect("the stream stops");
}

/// The twin is on air as the backup when A returns under another number. It is listed first
/// and has A's identity, but it is not the camera that came back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_camera_comes_back_beside_its_twin_on_air() {
    if !in_own_process(
        module_path!(),
        "a_lost_camera_comes_back_beside_its_twin_on_air",
    ) {
        return;
    }
    const TWIN: &str = "/dev/video1";
    const RENUMBERED: &str = "/dev/video5";
    let fixture = Fixture::new();
    let a = bench(fixture.root());
    let twin = DiscoveredDevice {
        serial: a.serial.clone(),
        ..discovered(TWIN, "6-1", &plug("6-1", "6", "9", SERIAL, true))
    };
    let engine = engine_with(&fixture, vec![twin.clone(), a.clone()]);
    let mut params = uvc_start(&dual_codec_device(), "fixed", None);
    params.input_id = Some(A.into());
    engine.start(params).await.expect("the Start streams A");
    *engine.device_registry_guard() = registry_with_devices(vec![twin.clone()]);
    let source = {
        let inner = engine.inner.lock();
        let pipeline = &inner.session.as_ref().unwrap().pipeline;
        pipeline.by_name(&capture_leg_element_name(A, 0)).unwrap()
    };
    CaptureErrorRouter::live(Arc::clone(&engine.inner))
        .route(Some(source.upcast_ref()), "read failed");
    assert_eq!(active_input(&engine).as_deref(), Some(TWIN));
    let returned = DiscoveredDevice {
        id: RENUMBERED.into(),
        path: Some(RENUMBERED.into()),
        ..a
    };
    *engine.device_registry_guard() = registry_with_devices(vec![twin, returned]);
    let opens = opened_ports().len();
    recovery_pass(&engine);
    assert_eq!(opened_ports()[opens..], [Some("5-1"); 2]);
    assert!(waiting(&engine).0.is_empty());
    engine.stop(None).await.expect("the stream stops");
}

/// A lost camera whose node is gone rejoins on the first row discovery lists with its
/// stable identity. Two units discovery cannot tell apart are interchangeable to it:
/// each record keeps its own attachment, but which record a rejoin takes is this
/// order, not the unit the stream lost.
#[test]
fn a_rejoin_takes_the_first_row_discovery_cannot_tell_apart() {
    let lost = vec![A.to_string()];
    let identity = || Some("2ca3:0023:A1B2C3D4E5".to_string());
    let twins = [
        ("/dev/video5".to_string(), identity()),
        ("/dev/video6".to_string(), identity()),
    ];
    assert_eq!(
        plan_rejoins(&lost, &twins, |_| identity(), |_, _| false, |_| true),
        [Rejoin {
            present_id: "/dev/video5".into(),
            cleared_degraded_id: Some(A.into()),
        }]
    );
}
