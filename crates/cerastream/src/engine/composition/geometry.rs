//! Output-pixel rectangles and the ordered writes consumed by the compositor.

use cerastream_ipc::constants::COMPOSITION_RECT_MIN;
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{CompositionConfig, CompositionLayout, CompositionRect};

use super::CompositionProperty;

pub(super) fn validate(config: &CompositionConfig) -> Result<(), EngineError> {
    match (config.layout, config.rect.as_ref()) {
        (CompositionLayout::Custom, None) => Err(EngineError::ParamsInvalid(
            "composition-rect-missing: custom layout requires rect".into(),
        )),
        (CompositionLayout::Custom, Some(rect)) => {
            if [rect.x, rect.y, rect.width, rect.height]
                .iter()
                .any(|value| !value.is_finite() || *value < 0.0)
                || rect.x + rect.width > 1.0
                || rect.y + rect.height > 1.0
                || rect.width < COMPOSITION_RECT_MIN
                || rect.height < COMPOSITION_RECT_MIN
            {
                return Err(EngineError::ParamsInvalid(
                    "composition-rect-range: rect must fit the frame with sides at least 0.125"
                        .into(),
                ));
            }
            Ok(())
        }
        (_, Some(_)) => Err(EngineError::ParamsInvalid(
            "composition-rect-unexpected: preset layouts do not accept rect".into(),
        )),
        (_, None) => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PixelRect(pub(crate) [i32; 4]);

impl PixelRect {
    pub(crate) fn from_rect(rect: &CompositionRect, frame: (u32, u32)) -> Self {
        let even_floor = |value: f64| (value.floor() as i32) & !1;
        let (w, h) = (f64::from(frame.0), f64::from(frame.1));
        let x = even_floor(rect.x * w);
        let y = even_floor(rect.y * h);
        Self([
            x,
            y,
            even_floor(rect.width * w).max(2).min(even_floor(w) - x),
            even_floor(rect.height * h).max(2).min(even_floor(h) - y),
        ])
    }

    pub(crate) fn properties(self) -> [(&'static str, i32); 4] {
        let Self([x, y, w, h]) = self;
        [("xpos", x), ("ypos", y), ("width", w), ("height", h)]
    }
}

pub(crate) fn pad_rectangle(
    config: &CompositionConfig,
    pad: u32,
    frame: (u32, u32),
) -> Option<PixelRect> {
    if config.layout != CompositionLayout::Custom {
        return None;
    }
    config.rect.as_ref().map(|rect| {
        if pad == super::PRIMARY_PAD_INDEX {
            PixelRect([0, 0, frame.0 as i32, frame.1 as i32])
        } else {
            PixelRect::from_rect(rect, frame)
        }
    })
}

fn rectangle_property(pad: u32, values: [Option<i32>; 4]) -> CompositionProperty {
    let [xpos, ypos, width, height] = values;
    CompositionProperty::Rect {
        pad,
        xpos,
        ypos,
        width,
        height,
    }
}

pub(super) fn write_live_rectangles(
    configs: (&CompositionConfig, &CompositionConfig),
    frame: (u32, u32),
    mut write: impl FnMut(CompositionProperty),
) {
    let (current, next) = configs;
    let Some(PixelRect([x, y, w, h])) = pad_rectangle(next, 1, frame) else {
        return;
    };
    match pad_rectangle(current, 1, frame) {
        Some(PixelRect([_, _, old_w, old_h])) => {
            // Shrink before moving, then grow: each individual pad write stays in frame.
            for values in [
                [None, None, Some(old_w.min(w)), None],
                [None, None, None, Some(old_h.min(h))],
                [Some(x), None, None, None],
                [None, Some(y), None, None],
                [None, None, Some(w), None],
                [None, None, None, Some(h)],
            ] {
                write(rectangle_property(1, values));
            }
        }
        None => {
            for pad in [super::PRIMARY_PAD_INDEX, super::SECONDARY_PAD_INDEX] {
                if let Some(PixelRect(values)) = pad_rectangle(next, pad, frame) {
                    write(rectangle_property(pad, values.map(Some)));
                }
            }
        }
    }
}
