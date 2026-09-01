use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::sync::OnceLock;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::graph::{resolve_converter_factory, ProbedConverter};
use cerastream_hal::CaptureConverter;
use cerastream_ipc::error::EngineError;

static CONVERTER_ENDPOINTS: OnceLock<Vec<ProbedConverter>> = OnceLock::new();

pub(super) fn resolve(selection: CaptureConverter) -> Result<String, EngineError> {
    match selection {
        CaptureConverter::Factory(factory) => Ok(factory.to_string()),
        CaptureConverter::V4l2Identity { driver, card } => {
            let endpoints = CONVERTER_ENDPOINTS.get_or_init(detect_v4l2_converters);
            resolve_converter_factory(driver, card, endpoints)
                .map(str::to_string)
                .ok_or_else(|| {
                    EngineError::Internal(format!(
                        "no V4L2 converter factory matched driver={driver} card={card}"
                    ))
                })
        }
    }
}

fn detect_v4l2_converters() -> Vec<ProbedConverter> {
    if gst::init().is_err() {
        return Vec::new();
    }
    gst::Registry::get()
        .features(gst::ElementFactory::static_type())
        .into_iter()
        .filter_map(|feature| feature.downcast::<gst::ElementFactory>().ok())
        .filter(|factory| is_v4l2_converter_factory(factory.name().as_str()))
        .filter_map(|factory| probe_factory(&factory))
        .collect()
}

fn is_v4l2_converter_factory(factory: &str) -> bool {
    factory == "v4l2convert" || (factory.starts_with("v4l2video") && factory.ends_with("convert"))
}

fn probe_factory(factory: &gst::ElementFactory) -> Option<ProbedConverter> {
    let element = factory.create().build().ok()?;
    element.find_property("device")?;
    let node = element.property_value("device").get::<String>().ok()?;
    let (driver, card) = querycap_identity(&node)?;
    Some(ProbedConverter::new(
        factory.name().as_str(),
        node,
        driver,
        card,
    ))
}

const VIDIOC_QUERYCAP: libc::c_ulong = (2 << 30) | (104 << 16) | (0x56 << 8);

#[repr(C)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

const _: () = assert!(std::mem::size_of::<V4l2Capability>() == 104);

fn querycap_identity(node: &str) -> Option<(String, String)> {
    let file = OpenOptions::new().read(true).write(true).open(node).ok()?;
    let mut capability = V4l2Capability {
        driver: [0; 16],
        card: [0; 32],
        bus_info: [0; 32],
        version: 0,
        capabilities: 0,
        device_caps: 0,
        reserved: [0; 3],
    };
    // SAFETY: [Category 8 — FFI boundary] `capability` has the kernel's exact
    // repr(C) `v4l2_capability` layout and remains valid and exclusively borrowed
    // for the duration of this read-only ioctl; `file` owns a live descriptor.
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            VIDIOC_QUERYCAP,
            std::ptr::from_mut(&mut capability),
        )
    };
    (result == 0).then(|| {
        Some((
            nul_terminated(&capability.driver)?,
            nul_terminated(&capability.card)?,
        ))
    })?
}

fn nul_terminated(field: &[u8]) -> Option<String> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).ok().map(str::to_string)
}
