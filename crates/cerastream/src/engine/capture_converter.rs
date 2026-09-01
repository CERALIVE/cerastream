use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::sync::OnceLock;

use gstreamer as gst;
use gstreamer::prelude::*;

use cerastream_core::graph::{
    resolve_converter_factory, resolve_preferred_converter_factory, ConverterPreference,
    ProbedConverter,
};
use cerastream_hal::{CaptureConverter, V4l2Format};
use cerastream_ipc::error::EngineError;

static CONVERTER_ENDPOINTS: OnceLock<Vec<ProbedConverter>> = OnceLock::new();

pub(super) fn resolve(selection: CaptureConverter) -> Result<String, EngineError> {
    match selection {
        CaptureConverter::Factory(factory) => Ok(factory.to_string()),
        CaptureConverter::V4l2Identity { .. } | CaptureConverter::V4l2PreferredIdentity { .. } => {
            let endpoints = CONVERTER_ENDPOINTS.get_or_init(detect_v4l2_converters);
            let factory = resolve_from_probe(selection, endpoints)?;
            if let Some(endpoint) = endpoints
                .iter()
                .find(|endpoint| endpoint.factory == factory)
            {
                eprintln!(
                    "capture converter selected: factory={} node={} driver={} card={} advertises_nv16m={}",
                    endpoint.factory,
                    endpoint.node,
                    endpoint.driver,
                    endpoint.card,
                    endpoint.advertises_nv16m
                );
            }
            Ok(factory)
        }
    }
}

pub(super) fn resolve_from_probe(
    selection: CaptureConverter,
    endpoints: &[ProbedConverter],
) -> Result<String, EngineError> {
    let factory = match selection {
        CaptureConverter::Factory(factory) => Some(factory),
        CaptureConverter::V4l2Identity { driver, card } => {
            resolve_converter_factory(driver, card, endpoints)
        }
        CaptureConverter::V4l2PreferredIdentity {
            driver,
            preferred_card_prefix,
            preferred_unsafe_format,
            fallback_card,
        } => match preferred_unsafe_format {
            V4l2Format::Nv16M => resolve_preferred_converter_factory(
                ConverterPreference {
                    driver,
                    preferred_card_prefix,
                    fallback_card,
                },
                endpoints,
            ),
        },
    };
    factory.map(str::to_string).ok_or_else(|| {
        EngineError::Internal("no safe V4L2 converter factory matched the platform policy".into())
    })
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
    let (driver, card, advertises_nv16m) = probe_v4l2(&node)?;
    Some(ProbedConverter {
        factory: factory.name().to_string(),
        node,
        driver,
        card,
        advertises_nv16m,
    })
}

const VIDIOC_QUERYCAP: libc::c_ulong = (2 << 30) | (104 << 16) | (0x56 << 8);
const VIDIOC_ENUM_FMT: libc::c_ulong = (3 << 30) | (64 << 16) | (0x56 << 8) | 2;
const V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;
const V4L2_PIX_FMT_NV16M: u32 = u32::from_le_bytes(*b"NM16");
const _: () = assert!(V4L2_PIX_FMT_NV16M == 0x3631_4d4e);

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

fn probe_v4l2(node: &str) -> Option<(String, String, bool)> {
    let file = OpenOptions::new().read(true).write(true).open(node).ok()?;
    let (driver, card) = querycap_identity(&file)?;
    Some((driver, card, advertises_nv16m(&file)?))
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

fn advertises_nv16m(file: &File) -> Option<bool> {
    let mut index = 0_u32;
    let mut saw_format = false;
    loop {
        let mut description = V4l2FormatDescription {
            index,
            kind: V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
            flags: 0,
            description: [0; 32],
            pixel_format: 0,
            mbus_code: 0,
            reserved: [0; 3],
        };
        // SAFETY: [Category 8 — FFI boundary] `description` has the exact
        // repr(C) `v4l2_fmtdesc` layout and is exclusively borrowed for this
        // ioctl; the kernel may write only within that 64-byte object.
        let result = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                VIDIOC_ENUM_FMT,
                std::ptr::from_mut(&mut description),
            )
        };
        if result == 0 {
            saw_format = true;
            if description.pixel_format == V4L2_PIX_FMT_NV16M {
                return Some(true);
            }
            index = index.checked_add(1)?;
            continue;
        }
        let exhausted = std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL);
        return (saw_format && exhausted).then_some(false);
    }
}

fn nul_terminated(field: &[u8]) -> Option<String> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).ok().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv16m_fourcc_matches_the_v4l2_uapi_byte_order() {
        assert_eq!(V4L2_PIX_FMT_NV16M, u32::from_le_bytes(*b"NM16"));
        assert_eq!(V4L2_PIX_FMT_NV16M, 0x3631_4d4e);
    }
}
