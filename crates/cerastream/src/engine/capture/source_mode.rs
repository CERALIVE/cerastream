use cerastream_core::graph::config_mapping::framerate_from_wire;
use cerastream_core::graph::{Framerate, Overrides, Resolution};
use cerastream_core::sources::{CapsEntry, DiscoveredDevice};

use super::orientation::{fraction, lacks_standard_sizes, ExactMode};

pub(crate) const FRAMERATES_DESCENDING: [Framerate; 6] = [
    Framerate::F60,
    Framerate::F5994,
    Framerate::F50,
    Framerate::F30,
    Framerate::F2997,
    Framerate::F25,
];

const RESOLUTIONS_DESCENDING: [Resolution; 5] = [
    Resolution::P2160,
    Resolution::P1440,
    Resolution::P1080,
    Resolution::P720,
    Resolution::P480,
];

pub(crate) fn rate_value(fraction: &str) -> Option<f64> {
    let (num, den) = fraction.split_once('/').unwrap_or((fraction, "1"));
    let num: f64 = num.trim().parse().ok()?;
    let den: f64 = den.trim().parse().ok()?;
    (den != 0.0).then_some(num / den)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceModeClass {
    Native,
    Retimed,
    Rescaled,
    RetimedRescaled,
    Unusable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceMode {
    pub(crate) resolution: Resolution,
    pub(crate) framerate: Framerate,
    pub(crate) class: SourceModeClass,
}

pub(crate) fn resolve_source_mode(
    device: &DiscoveredDevice,
    media_type: &str,
    session: &Overrides,
) -> SourceMode {
    let requested = SourceMode {
        resolution: session.resolution.unwrap_or(Resolution::P480),
        framerate: session.framerate.unwrap_or(Framerate::F30),
        class: SourceModeClass::Unusable,
    };
    let (Some(requested_resolution), Some(requested_rate)) =
        (session.resolution, session.framerate)
    else {
        return requested;
    };
    let (max_w, max_h) = requested_resolution.dims();
    let entries: Vec<_> = device
        .caps_entries
        .iter()
        .filter(|entry| entry.media_type == media_type)
        .collect();

    let resolution = RESOLUTIONS_DESCENDING.into_iter().find(|candidate| {
        let (w, h) = candidate.dims();
        w <= max_w
            && h <= max_h
            && entries.iter().any(|entry| {
                (entry.width == Some(w) && entry.height == Some(h))
                    // A width LIST cannot be cached as a scalar. At its known
                    // height, retain the requested width instead of inventing
                    // a lower ceiling from unrelated scalar entries.
                    || (candidate == &requested_resolution
                        && entry.width.is_none()
                        && entry.height == Some(h))
            })
    });
    let Some(resolution) = resolution else {
        return requested;
    };
    let geometry = resolution.dims();
    let scoped: Vec<_> = entries
        .iter()
        .filter(|entry| entry.width == Some(geometry.0) && entry.height == Some(geometry.1))
        .flat_map(|entry| entry.framerates.iter())
        .collect();
    // The scalar cache cannot spell a width list; use the media family's
    // device-wide rates only when the chosen geometry has no scoped ladder.
    let advertised: Vec<_> = if scoped.is_empty() {
        entries
            .iter()
            .flat_map(|entry| entry.framerates.iter())
            .collect()
    } else {
        scoped
    };
    let ceiling = rate_value(requested_rate.fraction());
    let framerate = FRAMERATES_DESCENDING.into_iter().find(|candidate| {
        let candidate_value = rate_value(candidate.fraction());
        candidate_value.is_some_and(|value| ceiling.is_some_and(|limit| value <= limit))
            && advertised
                .iter()
                .filter_map(|rate| rate_value(rate))
                .any(|fps| framerate_from_wire(fps).ok() == Some(*candidate))
    });
    let Some(framerate) = framerate else {
        return requested;
    };
    let class = match (
        resolution == requested_resolution,
        framerate == requested_rate,
    ) {
        (true, true) => SourceModeClass::Native,
        (true, false) => SourceModeClass::Retimed,
        (false, true) => SourceModeClass::Rescaled,
        (false, false) => SourceModeClass::RetimedRescaled,
    };
    SourceMode {
        resolution,
        framerate,
        class,
    }
}

/// `session` for a backup that can use any rate it has, unless one is set.
pub(crate) fn at_any_rate(session: &Overrides) -> Overrides {
    Overrides {
        framerate: session.framerate.or(Some(Framerate::F60)),
        ..session.clone()
    }
}

/// The largest size within the session's that a camera with none of the presets has, at its
/// fastest rate within the session's. `None` if it lists none, so its refusal stays visible.
/// Without `bars` only a preset size counts: a picture of any other shape would be stretched.
pub(crate) fn best_own_mode(
    device: &DiscoveredDevice,
    media_type: &str,
    session: &Overrides,
    bars: bool,
) -> Option<ExactMode> {
    let session = at_any_rate(session);
    if resolve_source_mode(device, media_type, &session).class != SourceModeClass::Unusable {
        return None;
    }
    let (max_w, max_h) = session.resolution?.dims();
    let ceiling = rate_value(session.framerate?.fraction())?;
    let entries = device.caps_entries.iter();
    let modes = entries
        .filter(|entry| entry.media_type == media_type)
        .filter_map(|entry| Some((entry.width.zip(entry.height)?, &entry.framerates)))
        .filter(|((w, h), _)| *w <= max_w && *h <= max_h)
        .filter(|(size, _)| bars || RESOLUTIONS_DESCENDING.iter().any(|r| r.dims() == *size))
        .flat_map(|(size, rates)| {
            let rates = rates.iter().filter_map(|rate| fraction(rate));
            rates.map(move |rate| ExactMode { size, rate })
        });
    modes.filter(|mode| mode.fps() <= ceiling).max_by(|a, b| {
        let area = |mode: &ExactMode| mode.size.0 * mode.size.1;
        area(a).cmp(&area(b)).then(a.fps().total_cmp(&b.fps()))
    })
}

/// Whether `device` lists modes, but none of `size`. A width given only as a range can be any. A
/// camera with only 4:3 sizes lacks none with `bars`: it opens at one of its own, whatever is set.
pub(crate) fn lacks_size(
    device: &DiscoveredDevice,
    media_type: &str,
    size: Resolution,
    bars: bool,
) -> bool {
    let (width, height) = size.dims();
    lists_only(device, media_type, |entry| {
        entry.width.is_some_and(|w| w != width) || entry.height.is_some_and(|h| h != height)
    }) && !(bars && lacks_standard_sizes(device, media_type))
}

/// Whether `device` lists modes, but none that reaches `size`. A camera with only 4:3 sizes reaches
/// the one that has as many lines.
pub(crate) fn falls_short(device: &DiscoveredDevice, media_type: &str, size: Resolution) -> bool {
    let (width, height) = size.dims();
    let by_lines = lacks_standard_sizes(device, media_type);
    lists_only(device, media_type, |entry| {
        let narrow = entry.width.is_some_and(|w| w < width) && !by_lines;
        narrow || entry.height.is_some_and(|h| h < height)
    })
}

/// Whether `device` has no mode to open at as a backup of `session`: each is too large or too fast.
/// One with only 4:3 sizes opens at a larger one too with `bars`, so only its rates count.
pub(crate) fn none_within(
    device: &DiscoveredDevice,
    media_type: &str,
    session: &Overrides,
    bars: bool,
) -> bool {
    let opens = |session: &Overrides| {
        resolve_source_mode(device, media_type, session).class != SourceModeClass::Unusable
            || best_own_mode(device, media_type, session, bars).is_some()
    };
    if opens(session) {
        return false;
    }
    let any_size = Overrides {
        resolution: Some(Resolution::P2160),
        ..session.clone()
    };
    !(bars && lacks_standard_sizes(device, media_type) && opens(&any_size))
}

fn lists_only(
    device: &DiscoveredDevice,
    media_type: &str,
    other: impl Fn(&CapsEntry) -> bool,
) -> bool {
    let entries = device.caps_entries.iter();
    let mut modes = entries
        .filter(|entry| entry.media_type == media_type)
        .peekable();
    modes.peek().is_some() && modes.all(other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_core::sources::DeviceKind;

    fn session(resolution: Resolution, framerate: Framerate) -> Overrides {
        Overrides {
            resolution: Some(resolution),
            framerate: Some(framerate),
            ..Overrides::default()
        }
    }

    fn camera(entries: Vec<CapsEntry>) -> DiscoveredDevice {
        DiscoveredDevice::new(DeviceKind::Video, "Camera", None, None).with_caps_entries(entries)
    }

    #[test]
    fn a_camera_without_a_preset_uses_its_largest_mode_within_the_session() {
        let mode = |(w, h), rate| CapsEntry::new("image/jpeg").dims(w, h).framerate(rate);
        let own = |entries, resolution, framerate| {
            let session = Overrides {
                resolution: Some(resolution),
                framerate,
                ..Overrides::default()
            };
            best_own_mode(&camera(entries), "image/jpeg", &session, true)
        };
        let old = || {
            vec![
                mode((1600, 1200), "30/1"),
                mode((640, 480), "15/1"),
                mode((640, 480), "30/1"),
                mode((320, 240), "30/1"),
            ]
        };
        let found = |size, rate| Some(ExactMode { size, rate });
        let f25 = Some(Framerate::F25);
        assert_eq!(
            own(old(), Resolution::P1080, None),
            found((640, 480), (30, 1))
        );
        assert_eq!(
            own(old(), Resolution::P1080, f25),
            found((640, 480), (15, 1))
        );
        assert_eq!(
            own(old(), Resolution::P2160, None),
            found((1600, 1200), (30, 1))
        );
        // One with a preset opens at that, and one that lists nothing is still refused.
        let preset = vec![mode((640, 480), "30/1"), mode((1280, 720), "30/1")];
        assert_eq!(own(preset, Resolution::P1080, None), None);
        assert_eq!(own(vec![], Resolution::P1080, None), None);
    }

    /// What a camera opens at beside a 720p backup with 30 fps. Only one that has nothing there is
    /// opened in the mode the operator set.
    #[test]
    fn a_camera_has_none_within_the_session_if_all_its_modes_are_too_large_or_too_fast() {
        let mode = |(w, h), rate| CapsEntry::new("image/jpeg").dims(w, h).framerate(rate);
        let (hd, full) = ((1280, 720), (1920, 1080));
        let none = |entries| {
            let session = session(Resolution::P720, Framerate::F30);
            none_within(&camera(entries), "image/jpeg", &session, true)
        };
        assert!(none(vec![mode(full, "30/1")]), "too large");
        assert!(none(vec![mode(hd, "60/1")]), "too fast");
        assert!(none(vec![mode(full, "30/1"), mode(hd, "60/1")]), "both");
        assert!(!none(vec![mode(full, "30/1"), mode(hd, "30/1")]));
        assert!(!none(vec![mode(full, "30/1"), mode((640, 480), "15/1")]));
        // One with only 4:3 sizes opens at a larger one too, but not at a faster one.
        assert!(!none(vec![mode((1440, 1080), "30/1")]));
        assert!(none(vec![mode((1440, 1080), "60/1")]), "4:3, too fast");
    }

    /// An older converter adds no bars, so a camera is only opened at a size of the stream's shape.
    #[test]
    fn without_bars_a_camera_opens_only_at_a_preset_size() {
        const JPEG: &str = "image/jpeg";
        let camera = |modes: &[((u32, u32), &str)]| {
            let mode =
                |&((w, h), rate): &(_, &str)| CapsEntry::new(JPEG).dims(w, h).framerate(rate);
            camera(modes.iter().map(mode).collect())
        };
        let session = session(Resolution::P720, Framerate::F30);
        let four_by_three = camera(&[((1440, 1080), "30/1"), ((960, 720), "30/1")]);
        let mixed = camera(&[((1920, 1080), "30/1"), ((640, 480), "30/1")]);
        let slow = camera(&[((1280, 720), "15/1"), ((960, 720), "30/1")]);
        for (camera, bars, own, none, lacks) in [
            (&four_by_three, true, Some((960, 720)), false, false),
            (&four_by_three, false, None, true, true),
            (&mixed, true, Some((640, 480)), false, true),
            (&mixed, false, None, true, true),
            (&slow, true, Some((1280, 720)), false, false),
            (&slow, false, Some((1280, 720)), false, false),
        ] {
            let case = format!("{:?}, bars {bars}", camera.caps_entries);
            let mode = best_own_mode(camera, JPEG, &session, bars);
            assert_eq!(mode.map(|mode| mode.size), own, "{case}");
            assert_eq!(none_within(camera, JPEG, &session, bars), none, "{case}");
            let lacks_it = lacks_size(camera, JPEG, Resolution::P720, bars);
            assert_eq!(lacks_it, lacks, "{case}");
        }
    }

    fn brio() -> DiscoveredDevice {
        // The width LIST {4096,3840} is not representable by CapsEntry's scalar width.
        camera(vec![CapsEntry {
            media_type: "image/jpeg".to_string(),
            width: None,
            height: Some(2160),
            framerates: ["30/1", "24/1", "20/1", "15/1", "10/1", "15/2", "5/1"]
                .map(str::to_string)
                .to_vec(),
        }])
    }

    #[test]
    fn source_mode_brio_unspelled_width_retimes_without_rescaling() {
        // Given the BRIO's unspellable width list and a 4K59.94 session,
        let device = brio();
        // When resolving its MJPEG source mode,
        let mode = resolve_source_mode(
            &device,
            "image/jpeg",
            &session(Resolution::P2160, Framerate::F5994),
        );
        // Then its 4K30 mode remains possible despite the missing scalar width.
        assert_eq!(
            mode,
            SourceMode {
                resolution: Resolution::P2160,
                framerate: Framerate::F30,
                class: SourceModeClass::Retimed
            }
        );
    }

    #[test]
    fn source_mode_1080p_ceiling_rescales_at_the_same_rate() {
        let device = camera(vec![CapsEntry::new("image/jpeg")
            .dims(1920, 1080)
            .framerate("30/1")]);
        let mode = resolve_source_mode(
            &device,
            "image/jpeg",
            &session(Resolution::P2160, Framerate::F30),
        );
        assert_eq!(
            mode,
            SourceMode {
                resolution: Resolution::P1080,
                framerate: Framerate::F30,
                class: SourceModeClass::Rescaled
            }
        );
    }

    #[test]
    fn source_mode_both_axes_step_down_within_the_selected_media_family() {
        let device = camera(vec![
            CapsEntry::new("image/jpeg")
                .dims(1920, 1080)
                .framerate("25/1"),
            CapsEntry::new("video/x-h264")
                .dims(3840, 2160)
                .framerate("30/1"),
        ]);
        let mode = resolve_source_mode(
            &device,
            "image/jpeg",
            &session(Resolution::P2160, Framerate::F30),
        );
        assert_eq!(
            mode,
            SourceMode {
                resolution: Resolution::P1080,
                framerate: Framerate::F25,
                class: SourceModeClass::RetimedRescaled,
            }
        );
    }

    #[test]
    fn fractional_backups_keep_the_advertised_preset_above_25() {
        let actual = [
            (Framerate::F2997, "30000/1001"),
            (Framerate::F5994, "10000000/166833"),
            (Framerate::F2997, "30/1"),
            (Framerate::F5994, "60/1"),
        ]
        .map(|(ceiling, rate)| {
            let device = camera(vec![
                CapsEntry::new("video/x-h264")
                    .dims(1920, 1080)
                    .framerate(rate),
                CapsEntry::new("video/x-h264")
                    .dims(1920, 1080)
                    .framerate("25/1"),
            ]);
            resolve_source_mode(
                &device,
                "video/x-h264",
                &session(Resolution::P1080, ceiling),
            )
            .framerate
        });
        assert_eq!(
            actual,
            [
                Framerate::F2997,
                Framerate::F5994,
                Framerate::F25,
                Framerate::F25
            ]
        );
    }

    #[test]
    fn source_mode_exact_session_is_native_and_byte_identical() {
        let device = camera(vec![CapsEntry::new("image/jpeg")
            .dims(1920, 1080)
            .framerate("60000/1001")]);
        let requested = session(Resolution::P1080, Framerate::F5994);
        let mode = resolve_source_mode(&device, "image/jpeg", &requested);
        assert_eq!(
            mode,
            SourceMode {
                resolution: requested.resolution.unwrap(),
                framerate: requested.framerate.unwrap(),
                class: SourceModeClass::Native
            }
        );
        assert_eq!(mode.resolution.dims(), requested.resolution.unwrap().dims());
        assert_eq!(
            mode.framerate.fraction(),
            requested.framerate.unwrap().fraction()
        );
    }

    #[test]
    fn source_mode_unusable_keeps_both_requested_axes() {
        let requested = session(Resolution::P2160, Framerate::F5994);
        for device in [
            camera(vec![]),
            camera(vec![CapsEntry::new("video/x-h264")
                .dims(3840, 2160)
                .framerate("30/1")]),
            camera(vec![CapsEntry::new("image/jpeg")
                .dims(1920, 1080)
                .framerate("24/1")]),
        ] {
            let mode = resolve_source_mode(&device, "image/jpeg", &requested);
            assert_eq!(
                mode,
                SourceMode {
                    resolution: Resolution::P2160,
                    framerate: Framerate::F5994,
                    class: SourceModeClass::Unusable
                }
            );
        }
    }

    #[test]
    fn source_mode_every_session_pair_stays_under_both_ceilings() {
        const RESOLUTIONS: [Resolution; 5] = [
            Resolution::P2160,
            Resolution::P1440,
            Resolution::P1080,
            Resolution::P720,
            Resolution::P480,
        ];
        const RATES: [Framerate; 6] = [
            Framerate::F60,
            Framerate::F5994,
            Framerate::F50,
            Framerate::F30,
            Framerate::F2997,
            Framerate::F25,
        ];
        let ladders = [
            brio(),
            camera(vec![
                CapsEntry::new("image/jpeg")
                    .dims(1920, 1080)
                    .framerate("30/1"),
                CapsEntry::new("image/jpeg")
                    .dims(1280, 720)
                    .framerate("25/1"),
            ]),
            camera(vec![
                CapsEntry::new("image/jpeg")
                    .dims(3840, 2160)
                    .framerate("60/1"),
                CapsEntry::new("image/jpeg")
                    .dims(852, 480)
                    .framerate("25/1"),
            ]),
        ];
        for device in &ladders {
            for resolution in RESOLUTIONS {
                for framerate in RATES {
                    let mode =
                        resolve_source_mode(device, "image/jpeg", &session(resolution, framerate));
                    let (w, h) = mode.resolution.dims();
                    let (max_w, max_h) = resolution.dims();
                    assert!(
                        w <= max_w && h <= max_h,
                        "{resolution:?} {framerate:?}: {mode:?}"
                    );
                    assert!(
                        super::rate_value(mode.framerate.fraction()).unwrap()
                            <= super::rate_value(framerate.fraction()).unwrap(),
                        "{resolution:?} {framerate:?}: {mode:?}"
                    );
                }
            }
        }
    }
}
