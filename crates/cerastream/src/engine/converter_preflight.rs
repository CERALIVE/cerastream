use cerastream_core::graph::{preflight_element, ElementSpec};
use cerastream_hal::CaptureNormalization;
use cerastream_ipc::error::CaptureCause;
use cerastream_ipc::messages::PlatformConverter;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedCaptureNormalization {
    pub(super) element: String,
    pub(super) converter_properties: &'static [(&'static str, &'static str)],
    pub(super) source_io_mode: Option<&'static str>,
    pub(super) format: &'static str,
    pub(super) capability: PlatformConverter,
}

pub(super) fn resolve(
    normalization: CaptureNormalization,
) -> Result<ResolvedCaptureNormalization, CaptureCause> {
    resolve_with(normalization, |element| {
        gstreamer::init().is_ok() && preflight_element(&ElementSpec::new(element)).is_ok()
    })
}

pub(super) fn capability(normalization: CaptureNormalization) -> PlatformConverter {
    resolve(normalization)
        .map(|normalization| normalization.capability)
        .unwrap_or(PlatformConverter::None)
}

fn resolve_with(
    normalization: CaptureNormalization,
    ready: impl FnOnce(&str) -> bool,
) -> Result<ResolvedCaptureNormalization, CaptureCause> {
    let (element, capability) = match normalization {
        CaptureNormalization::Rga { element, .. } if ready(element) => {
            (element, PlatformConverter::Librga)
        }
        CaptureNormalization::Rga { .. } => return Err(CaptureCause::NoSiliconConverter),
        CaptureNormalization::Software { element, .. } => (element, PlatformConverter::None),
    };
    Ok(ResolvedCaptureNormalization {
        element: element.to_string(),
        converter_properties: normalization.converter_properties(),
        source_io_mode: normalization.source_io_mode(),
        format: normalization.format(),
        capability,
    })
}

#[cfg(test)]
pub(super) fn resolve_from_probe(
    normalization: CaptureNormalization,
    ready: bool,
) -> Result<ResolvedCaptureNormalization, CaptureCause> {
    resolve_with(normalization, |_| ready)
}
