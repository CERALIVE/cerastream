//! The single conversion site between the `docs/adr/schema.md` wire contract
//! (`StartParams.resolution` / `StartParams.framerate`, 0.4.0 additive) and the
//! graph's realizable [`Resolution`] / [`Framerate`] surface.
//!
//! The wire carries `resolution` as the pixel form `"WxH"` (e.g. `"1920x1080"`,
//! never a UI token like `"1080p"`) and `framerate` as an `f64` (e.g. `29.97`).
//! Both are constrained to the graph's supported surface: a value the builder
//! cannot realize is a typed [`ParamsInvalid`], never a silent nearest-fit. The
//! IPC layer maps [`ParamsInvalid`] onto the Tier-1 wire code
//! `cerastream.params.invalid` (`RpcErrorCode::ParamsInvalid`).
//!
//! This module is pure (no gst, no I/O) and is the ONLY place wire ↔ graph
//! resolution/framerate conversion happens — the field-driven `build_session`
//! rewrite consumes it rather than re-deriving the mapping. The one UI token the
//! engine reads is a capability descriptor's `default_resolution` label
//! (`"1080p"`), through [`resolution_from_label`].

use super::spec::{Framerate, Resolution};

/// A wire resolution/framerate value the graph cannot realize. Maps onto the
/// Tier-1 wire error `cerastream.params.invalid` at the IPC boundary.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ParamsInvalid {
    #[error("unsupported resolution '{0}' (expected pixel form WxH matching a supported preset)")]
    Resolution(String),
    #[error("unsupported framerate {0} fps")]
    Framerate(f64),
}

/// Every [`Resolution`] preset, in ascending order — the search space for the
/// pixel-form lookup and the source of truth `dims()` is matched against.
pub const RESOLUTIONS: [Resolution; 5] = [
    Resolution::P480,
    Resolution::P720,
    Resolution::P1080,
    Resolution::P1440,
    Resolution::P2160,
];

/// Every [`Framerate`] preset with its exact `f64` wire value.
const FRAMERATES: [(Framerate, f64); 6] = [
    (Framerate::F25, 25.0),
    (Framerate::F2997, 29.97),
    (Framerate::F30, 30.0),
    (Framerate::F50, 50.0),
    (Framerate::F5994, 59.94),
    (Framerate::F60, 60.0),
];

/// Tolerance for matching an `f64` wire framerate against a preset — tight
/// enough to keep 29.97 and 30 distinct, loose enough for float representation.
const FRAMERATE_EPSILON: f64 = 0.01;

/// Map a wire `"WxH"` pixel string onto a [`Resolution`] preset. An unparseable
/// string or a pixel pair no preset realizes is a typed [`ParamsInvalid`].
pub fn resolution_from_wire(wire: &str) -> Result<Resolution, ParamsInvalid> {
    let dims = wire
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)));
    let Some(dims) = dims else {
        return Err(ParamsInvalid::Resolution(wire.to_string()));
    };
    RESOLUTIONS
        .into_iter()
        .find(|r| r.dims() == dims)
        .ok_or_else(|| ParamsInvalid::Resolution(wire.to_string()))
}

/// The wire `"WxH"` pixel string for a [`Resolution`] — the reverse of
/// [`resolution_from_wire`], used to report the resolved encode on `status`.
#[must_use]
pub fn resolution_to_wire(resolution: Resolution) -> String {
    let (w, h) = resolution.dims();
    format!("{w}x{h}")
}

/// Map a capability descriptor's `default_resolution` label (`"1080p"`) onto the
/// [`Resolution`] preset with that many lines; `None` for any other spelling.
#[must_use]
pub fn resolution_from_label(label: &str) -> Option<Resolution> {
    let lines = label.strip_suffix('p')?.parse::<u32>().ok()?;
    RESOLUTIONS.into_iter().find(|r| r.dims().1 == lines)
}

/// Map a wire `f64` framerate onto a [`Framerate`] preset. A value outside
/// `FRAMERATE_EPSILON` of every preset is a typed [`ParamsInvalid`].
pub fn framerate_from_wire(fps: f64) -> Result<Framerate, ParamsInvalid> {
    FRAMERATES
        .into_iter()
        .find(|(_, value)| (fps - value).abs() < FRAMERATE_EPSILON)
        .map(|(framerate, _)| framerate)
        .ok_or(ParamsInvalid::Framerate(fps))
}

/// The wire `f64` framerate for a [`Framerate`] — the reverse of
/// [`framerate_from_wire`], used to report the resolved encode on `status`.
#[must_use]
pub fn framerate_to_wire(framerate: Framerate) -> f64 {
    FRAMERATES
        .into_iter()
        .find(|(f, _)| *f == framerate)
        .map_or(0.0, |(_, value)| value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_maps_every_preset_pixel_form() {
        assert_eq!(resolution_from_wire("852x480").unwrap(), Resolution::P480);
        assert_eq!(resolution_from_wire("1280x720").unwrap(), Resolution::P720);
        assert_eq!(
            resolution_from_wire("1920x1080").unwrap(),
            Resolution::P1080
        );
        assert_eq!(
            resolution_from_wire("2560x1440").unwrap(),
            Resolution::P1440
        );
        assert_eq!(
            resolution_from_wire("3840x2160").unwrap(),
            Resolution::P2160
        );
    }

    #[test]
    fn resolution_round_trips_through_wire() {
        for r in RESOLUTIONS {
            assert_eq!(resolution_from_wire(&resolution_to_wire(r)).unwrap(), r);
        }
    }

    #[test]
    fn resolution_rejects_unsupported_and_malformed() {
        assert_eq!(
            resolution_from_wire("1024x768"),
            Err(ParamsInvalid::Resolution("1024x768".to_string()))
        );
        assert_eq!(
            resolution_from_wire("1080p"),
            Err(ParamsInvalid::Resolution("1080p".to_string()))
        );
        assert!(matches!(
            resolution_from_wire("x"),
            Err(ParamsInvalid::Resolution(_))
        ));
    }

    #[test]
    fn resolution_label_maps_by_line_count() {
        assert_eq!(resolution_from_label("480p"), Some(Resolution::P480));
        assert_eq!(resolution_from_label("720p"), Some(Resolution::P720));
        assert_eq!(resolution_from_label("1080p"), Some(Resolution::P1080));
        assert_eq!(resolution_from_label("1440p"), Some(Resolution::P1440));
        assert_eq!(resolution_from_label("2160p"), Some(Resolution::P2160));
        for label in ["1080", "1080i", "1920x1080", "p", "4k", ""] {
            assert_eq!(resolution_from_label(label), None, "{label:?}");
        }
    }

    #[test]
    fn framerate_maps_fractional_presets_to_legacy_variants() {
        assert_eq!(framerate_from_wire(29.97).unwrap(), Framerate::F2997);
        assert_eq!(
            framerate_from_wire(29.97).unwrap().fraction(),
            "7013/234",
            "29.97 keeps the legacy corpus fraction, never 30000/1001"
        );
        assert_eq!(framerate_from_wire(59.94).unwrap(), Framerate::F5994);
        assert_eq!(framerate_from_wire(59.94).unwrap().fraction(), "60000/1001");
    }

    #[test]
    fn framerate_maps_every_whole_preset() {
        assert_eq!(framerate_from_wire(25.0).unwrap(), Framerate::F25);
        assert_eq!(framerate_from_wire(30.0).unwrap(), Framerate::F30);
        assert_eq!(framerate_from_wire(50.0).unwrap(), Framerate::F50);
        assert_eq!(framerate_from_wire(60.0).unwrap(), Framerate::F60);
    }

    #[test]
    fn framerate_round_trips_through_wire() {
        for (framerate, _) in FRAMERATES {
            assert_eq!(
                framerate_from_wire(framerate_to_wire(framerate)).unwrap(),
                framerate
            );
        }
    }

    #[test]
    fn framerate_rejects_unsupported() {
        assert_eq!(
            framerate_from_wire(24.0),
            Err(ParamsInvalid::Framerate(24.0))
        );
        assert_eq!(
            framerate_from_wire(23.976),
            Err(ParamsInvalid::Framerate(23.976))
        );
    }

    #[test]
    fn framerate_keeps_2997_and_30_distinct() {
        assert_eq!(framerate_from_wire(29.97).unwrap(), Framerate::F2997);
        assert_eq!(framerate_from_wire(30.0).unwrap(), Framerate::F30);
    }
}
