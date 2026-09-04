use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::sync::OnceLock;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::graph::properties::preflight_element;
use cerastream_core::graph::{resolve_converter_factory, ElementSpec, ProbedConverter};
use cerastream_hal::CaptureNormalization;
use cerastream_ipc::error::CaptureCause;
use cerastream_ipc::messages::PlatformConverter;

static CONVERTER_ENDPOINTS: OnceLock<Vec<ProbedConverter>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedCaptureNormalization {
    pub(super) element: String,
    pub(super) converter_properties: &'static [(&'static str, &'static str)],
    pub(super) source_io_mode: Option<&'static str>,
    pub(super) format: &'static str,
    pub(super) capability: PlatformConverter,
}

pub(super) fn resolve(
    preferred: CaptureNormalization,
    fallback: Option<CaptureNormalization>,
) -> Result<ResolvedCaptureNormalization, CaptureCause> {
    let endpoints = CONVERTER_ENDPOINTS.get_or_init(detect_v4l2_converters);
    resolve_with(
        preferred,
        fallback,
        |element| gst::init().is_ok() && preflight_element(&ElementSpec::new(element)).is_ok(),
        endpoints,
    )
}

pub(super) fn capability(
    preferred: CaptureNormalization,
    fallback: Option<CaptureNormalization>,
) -> PlatformConverter {
    resolve(preferred, fallback)
        .map(|normalization| normalization.capability)
        .unwrap_or(PlatformConverter::None)
}

fn resolve_with(
    preferred: CaptureNormalization,
    fallback: Option<CaptureNormalization>,
    rgaconvert_ready: impl FnOnce(&str) -> bool,
    endpoints: &[ProbedConverter],
) -> Result<ResolvedCaptureNormalization, CaptureCause> {
    match preferred {
        CaptureNormalization::Rga { element, .. } if rgaconvert_ready(element) => Ok(resolved(
            preferred,
            element.to_string(),
            PlatformConverter::Librga,
        )),
        CaptureNormalization::Rga { .. } => fallback
            .and_then(|normalization| resolve_v4l2_rga2(normalization, endpoints))
            .ok_or(CaptureCause::NoSiliconConverter),
        CaptureNormalization::V4l2Rga2 { .. } => {
            resolve_v4l2_rga2(preferred, endpoints).ok_or(CaptureCause::NoSiliconConverter)
        }
        CaptureNormalization::Software { element, .. } => Ok(resolved(
            preferred,
            element.to_string(),
            PlatformConverter::None,
        )),
    }
}

fn resolve_v4l2_rga2(
    normalization: CaptureNormalization,
    endpoints: &[ProbedConverter],
) -> Option<ResolvedCaptureNormalization> {
    let CaptureNormalization::V4l2Rga2 { driver, card, .. } = normalization else {
        return None;
    };
    let factory = resolve_converter_factory(driver, card, endpoints)?;
    if let Some(endpoint) = endpoints
        .iter()
        .find(|endpoint| endpoint.factory == factory)
    {
        eprintln!(
            "capture converter selected: factory={} node={} driver={} card={}",
            endpoint.factory, endpoint.node, endpoint.driver, endpoint.card
        );
    }
    Some(resolved(
        normalization,
        factory.to_string(),
        PlatformConverter::V4l2Rga2,
    ))
}

fn resolved(
    normalization: CaptureNormalization,
    element: String,
    capability: PlatformConverter,
) -> ResolvedCaptureNormalization {
    ResolvedCaptureNormalization {
        element,
        converter_properties: normalization.converter_properties(),
        source_io_mode: normalization.source_io_mode(),
        format: normalization.format(),
        capability,
    }
}

#[cfg(test)]
pub(super) fn resolve_from_probe(
    preferred: CaptureNormalization,
    fallback: Option<CaptureNormalization>,
    rgaconvert_ready: bool,
    endpoints: &[ProbedConverter],
) -> Result<ResolvedCaptureNormalization, CaptureCause> {
    resolve_with(preferred, fallback, |_| rgaconvert_ready, endpoints)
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
    let (driver, card) = probe_v4l2(&node)?;
    Some(ProbedConverter {
        factory: factory.name().to_string(),
        node,
        driver,
        card,
    })
}

const VIDIOC_QUERYCAP: libc::c_ulong = (2 << 30) | (104 << 16) | (0x56 << 8);
const VIDIOC_ENUM_FMT: libc::c_ulong = (3 << 30) | (64 << 16) | (0x56 << 8) | 2;
const V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;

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

#[repr(C)]
struct V4l2FormatDescription {
    index: u32,
    kind: u32,
    flags: u32,
    description: [u8; 32],
    pixel_format: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

const _: () = assert!(std::mem::size_of::<V4l2FormatDescription>() == 64);

fn probe_v4l2(node: &str) -> Option<(String, String)> {
    let file = OpenOptions::new().read(true).write(true).open(node).ok()?;
    let identity = querycap_identity(&file)?;
    has_m2m_output_format(&file).then_some(identity)
}

fn querycap_identity(file: &File) -> Option<(String, String)> {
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

fn has_m2m_output_format(file: &File) -> bool {
    let mut description = V4l2FormatDescription {
        index: 0,
        kind: V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
        flags: 0,
        description: [0; 32],
        pixel_format: 0,
        mbus_code: 0,
        reserved: [0; 3],
    };
    // SAFETY: [Category 8 — FFI boundary] `description` has the kernel's exact
    // repr(C) `v4l2_fmtdesc` layout and is exclusively borrowed for this ioctl;
    // the kernel may write only within that 64-byte object.
    unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            VIDIOC_ENUM_FMT,
            std::ptr::from_mut(&mut description),
        ) == 0
    }
}
