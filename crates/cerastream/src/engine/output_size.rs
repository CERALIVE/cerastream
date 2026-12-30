//! A stream lock is output geometry, never a camera mode.
use super::Engine;
use cerastream_core::graph::{config_mapping::RESOLUTIONS, normalization, Resolution};
use cerastream_hal::HardwareKind;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{PictureShape, StartParams};

mod frame;
mod live;
pub(super) mod measure;
mod reader;

type Size = (u32, u32);
const FALLBACK: Size = (640, 480);

fn invalid(reason: &str) -> EngineError {
    EngineError::ParamsInvalid(reason.into())
}

pub(crate) fn pixels(value: &str) -> Option<Size> {
    let (w, h) = value.split_once('x')?;
    let size: Size = (w.parse().ok()?, h.parse().ok()?);
    (wire(size) == value
        && size.0 >= 128
        && size.1 >= 128
        && size.0.is_multiple_of(2)
        && size.1.is_multiple_of(2))
    .then_some(size)
}

pub(super) fn wire((w, h): Size) -> String {
    format!("{w}x{h}")
}

fn landscape((w, h): Size) -> Size {
    (w.max(h), w.min(h))
}

pub(super) fn tier(shape: Option<PictureShape>, value: &str) -> Option<String> {
    shape?;
    let (w, h) = landscape(pixels(value)?);
    RESOLUTIONS
        .into_iter()
        .map(Resolution::dims)
        .find(|&(x, y)| w <= x && h <= y)
        .map(|(_, lines)| format!("{lines}p"))
}

/// A capture mode is a ceiling, not a request to enlarge the program.
pub(super) fn limit_to_backup(
    params: &mut StartParams,
    tier: Resolution,
) -> Result<(), EngineError> {
    if let Some(size) = params.locked_size.as_deref().and_then(pixels) {
        let (w, h) = landscape(size);
        let (max_w, max_h) = tier.dims();
        if w > max_w || h > max_h {
            refit(params, tier)?;
        }
    }
    Ok(())
}

pub(crate) fn fits(platform: HardwareKind, size: Size) -> bool {
    let max = cerastream_hal::profile(platform)
        .capabilities()
        .max_resolution;
    let (w, h) = landscape(size);
    w <= max.width && h <= max.height
}

/// Fit with integer cross-products so the strict half-percent boundary is
/// evaluated before rounding the shorter side down to an even pixel count.
// The program and its preview share orientation, near-box tolerance and even rounding.
pub(super) fn fit_inside((w, h): Size, feed: Size) -> Size {
    let (x, y) = landscape(feed);
    let a = u64::from(w) * u64::from(y);
    let b = u64::from(h) * u64::from(x);
    let (long, short) = if a.abs_diff(b) * 200 < a.max(b) {
        (w, h)
    } else if a > b {
        ((b / u64::from(y)) as u32 & !1, h)
    } else {
        (w, (a / u64::from(x)) as u32 & !1)
    };
    if feed.0 < feed.1 {
        (short, long)
    } else {
        (long, short)
    }
}

/// Whether a picture made for `canvas` fills `size` when it is only scaled down.
pub(super) fn shrinks_to(canvas: Size, size: Size) -> bool {
    let ((w, h), (x, y)) = (landscape(size), landscape(canvas));
    w <= x && h <= y && fit_inside((w, h), canvas) == size
}

fn compute(shape: PictureShape, (w, h): Size, feed: Option<Size>) -> Result<Size, EngineError> {
    match shape {
        PictureShape::Widescreen => Ok((w, h)),
        PictureShape::Vertical => Ok((h, w)),
        PictureShape::MatchFeed => {
            let feed = feed.ok_or_else(|| invalid("match-feed requires a locked picture size"))?;
            if feed.0.min(feed.1) == 0 {
                return Err(invalid("empty picture"));
            }
            let size = fit_inside((w, h), feed);
            if size.0.min(size.1) < 128 {
                return Err(invalid("picture side below 128 pixels"));
            }
            Ok(size)
        }
    }
}

pub(super) fn refit(params: &mut StartParams, tier: Resolution) -> Result<(), EngineError> {
    if let Some(shape) = params.picture_shape {
        let feed = params.locked_size.as_deref().and_then(pixels);
        params.locked_size = Some(wire(compute(shape, tier.dims(), feed)?));
    }
    Ok(())
}

pub(super) fn resolve(
    platform: HardwareKind,
    params: &StartParams,
    tier: Option<Resolution>,
) -> Result<Size, EngineError> {
    let bounds = tier.map_or(FALLBACK, Resolution::dims);
    let Some(shape) = params.picture_shape else {
        return if params.locked_size.is_some() {
            Err(invalid("locked_size requires picture_shape"))
        } else {
            Ok(bounds)
        };
    };
    if !available(platform) {
        return Err(invalid("picture shape requires fit support"));
    }
    if incompatible_layout(params) {
        return Err(invalid("two cameras require widescreen"));
    }
    let size = match &params.locked_size {
        Some(value) => pixels(value).ok_or_else(|| invalid("invalid locked_size"))?,
        None => compute(shape, bounds, None)?,
    };
    let box_size = landscape(size);
    if !fits(platform, size)
        || (shape != PictureShape::MatchFeed
            && (!(box_size == FALLBACK || RESOLUTIONS.iter().any(|tier| tier.dims() == box_size))
                || compute(shape, box_size, None)? != size))
    {
        return Err(invalid(
            "locked_size does not fit the platform or picture shape",
        ));
    }
    Ok(size)
}

/// The board template can carry scaling properties. Use the caps sent to
/// the encoder rather than a capture preset, also in the preflight child.
pub(crate) fn configure_encoder(graph: &mut cerastream_core::graph::GraphSpec, (w, h): Size) {
    if let Some(index) = graph.role_index(cerastream_core::graph::Role::Encoder) {
        let encoder = &mut graph.elements[index];
        if encoder.factory == "mpph265enc" {
            encoder
                .props
                .retain(|(key, _)| key != "width" && key != "height");
            encoder.props.extend([
                ("width".into(), w.to_string()),
                ("height".into(), h.to_string()),
            ]);
        }
    }
}

pub(super) fn available(platform: HardwareKind) -> bool {
    normalization::fit_available(matches!(
        cerastream_hal::profile(platform).capture_normalization(),
        cerastream_hal::CaptureNormalization::Rga { .. }
    ))
}

pub(super) fn needs_picture(params: &StartParams) -> bool {
    params.picture_shape == Some(PictureShape::MatchFeed) && params.locked_size.is_none()
}

fn incompatible_layout(params: &StartParams) -> bool {
    params.composition.is_some()
        && matches!(
            params.picture_shape,
            Some(PictureShape::Vertical | PictureShape::MatchFeed)
        )
}

impl Engine {
    pub(super) fn lock_output(&self, params: &mut StartParams) -> Result<(), EngineError> {
        if incompatible_layout(params) {
            return Err(EngineError::ShapeUnsupportedWithComposition);
        }
        if params.picture_shape.is_none() && params.locked_size.is_none() {
            return Ok(());
        }
        if needs_picture(params) {
            return if available(self.platform) {
                Ok(())
            } else {
                Err(invalid("picture shape requires fit support"))
            };
        }
        let mut tier = super::session::resolve_overrides(params)?.resolution;
        if tier.is_none() && params.locked_size.is_none() {
            tier = self.source_default_resolution(params)?;
        }
        params.locked_size = Some(wire(resolve(self.platform, params, tier)?));
        Ok(())
    }
}
