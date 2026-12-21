use std::str::FromStr;

use cerastream_core::graph::{audit_rk3588_graph, ElementSpec, GraphSpec};
use cerastream_ipc::error::CaptureCause;
use gstreamer as gst;

use super::super::converter_preflight::ResolvedCaptureNormalization;

mod color;
pub(crate) mod node;
pub(crate) use color::Colorimetry;

pub(crate) struct Target<'a> {
    pub out_caps: &'a str,
    pub transform_properties: &'a [(&'a str, &'a str)],
}

impl<'a> From<&'a str> for Target<'a> {
    fn from(out_caps: &'a str) -> Self {
        Self {
            out_caps,
            transform_properties: &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CurrentFormat {
    pub fourcc: [u8; 4],
    pub width: u32,
    pub height: u32,
    pub field: u32,
    pub framerate: String,
    pub colorimetry: Colorimetry,
}

impl CurrentFormat {
    fn format(&self) -> Result<&'static str, CaptureCause> {
        match &self.fourcc {
            b"NV12" => Ok("NV12"),
            b"NV16" => Ok("NV16"),
            b"BGR3" => Ok("BGR"),
            _ => Err(CaptureCause::UnsupportedFormat),
        }
    }
}

pub(crate) fn source(
    device: &str,
    current: &CurrentFormat,
) -> Result<Vec<ElementSpec>, CaptureCause> {
    if current.field != 1 {
        return Err(CaptureCause::InterlacedUnsupported);
    }
    let format = current.format()?;
    let (width, height, fps) = dimensions(current)?;
    let (input_color, _) = current
        .colorimetry
        .caps_colors(format, "NV12", current.height)?;
    let input = gst::Caps::builder("video/x-raw")
        .field("format", format)
        .field("width", width)
        .field("height", height)
        .field("framerate", fps)
        .field("interlace-mode", "progressive")
        .field("colorimetry", input_color)
        .build();
    Ok(vec![
        ElementSpec::new("v4l2src")
            .with_role(cerastream_core::graph::Role::VideoSource)
            .prop("device", device)
            .prop("io-mode", "dmabuf"),
        ElementSpec::caps(&input.to_string()),
    ])
}

pub(crate) fn build<'a>(
    device: &str,
    target: impl Into<Target<'a>>,
    current: &CurrentFormat,
    resolve_converter: impl FnOnce() -> Result<ResolvedCaptureNormalization, CaptureCause>,
) -> Result<GraphSpec, CaptureCause> {
    let Target {
        out_caps,
        transform_properties,
    } = target.into();
    // V4L2_FIELD_NONE alone proves progressive; ANY/unknown cannot authorize import.
    match current.field {
        1 => {}
        2..=9 => return Err(CaptureCause::InterlacedUnsupported),
        _ => return Err(CaptureCause::NegotiationFailed),
    }
    let format = current.format()?;
    gst::init().map_err(|_| CaptureCause::NegotiationFailed)?;
    let mut output = gst::Caps::from_str(out_caps).map_err(|_| CaptureCause::NegotiationFailed)?;
    if !output.is_fixed() || output.size() != 1 {
        return Err(CaptureCause::NegotiationFailed);
    }
    let target = output
        .make_mut()
        .structure_mut(0)
        .ok_or(CaptureCause::NegotiationFailed)?;
    let target_format = target
        .get::<String>("format")
        .map_err(|_| CaptureCause::NegotiationFailed)?;
    let target_field = target
        .get::<String>("interlace-mode")
        .unwrap_or_else(|_| "progressive".into());
    if target_field != "progressive" {
        return Err(CaptureCause::InterlacedUnsupported);
    }
    let (width, height, fps) = dimensions(current)?;
    let direct = transform_properties.is_empty()
        && format == "NV12"
        && target_format == "NV12"
        && target.get::<i32>("width") == Ok(width)
        && target.get::<i32>("height") == Ok(height)
        && target.get::<gst::Fraction>("framerate") == Ok(fps);
    let (_, output_color) =
        current
            .colorimetry
            .caps_colors(format, &target_format, current.height)?;
    target.set("colorimetry", output_color);
    target.set("interlace-mode", "progressive");
    let mut graph = GraphSpec::new();
    graph.elements = source(device, current)?;
    graph.link(0, 1);
    if !direct {
        let normalization = resolve_converter()?;
        if !transform_properties.is_empty()
            && normalization.capability != cerastream_ipc::messages::PlatformConverter::Librga
        {
            return Err(CaptureCause::UnsupportedFormat);
        }
        let converter = normalization.converter_properties.iter().fold(
            cerastream_core::graph::normalization::scaler(&normalization.element),
            |element, (name, value)| element.prop(name, *value),
        );
        let converter = transform_properties
            .iter()
            .fold(converter, |element, (name, value)| {
                element.prop(name, *value)
            });
        append(&mut graph, converter);
        append(&mut graph, ElementSpec::new("videorate"));
    }
    append(&mut graph, ElementSpec::caps(&output.to_string()));
    append(&mut graph, ElementSpec::new("queue"));
    audit_rk3588_graph(&graph).map_err(|_| CaptureCause::SoftwarePixelPathRejected)?;
    Ok(graph)
}

fn dimensions(current: &CurrentFormat) -> Result<(i32, i32, gst::Fraction), CaptureCause> {
    let width = i32::try_from(current.width).map_err(|_| CaptureCause::NegotiationFailed)?;
    let height = i32::try_from(current.height).map_err(|_| CaptureCause::NegotiationFailed)?;
    let (numer, denom) = current
        .framerate
        .split_once('/')
        .ok_or(CaptureCause::NegotiationFailed)?;
    let numer: i32 = numer.parse().map_err(|_| CaptureCause::NegotiationFailed)?;
    let denom: i32 = denom.parse().map_err(|_| CaptureCause::NegotiationFailed)?;
    if width <= 0 || height <= 0 || numer <= 0 || denom <= 0 {
        return Err(CaptureCause::NegotiationFailed);
    }
    Ok((width, height, gst::Fraction::new(numer, denom)))
}

fn append(graph: &mut GraphSpec, element: ElementSpec) {
    let previous = graph.elements.len() - 1;
    let next = graph.push(element);
    graph.link(previous, next);
}
