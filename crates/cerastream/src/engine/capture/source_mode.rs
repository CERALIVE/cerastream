use cerastream_core::graph::config_mapping::framerate_from_wire;
use cerastream_core::graph::{Framerate, Overrides, Resolution};
use cerastream_core::sources::{DiscoveredDevice, InputKind};

use super::orientation::{fraction, lacks_standard_sizes, ExactMode};
use crate::engine::preview_publish::{expanded_entries, spelled_out};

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
    let expanded = (!device.caps_details.is_empty()).then(|| expanded_entries(device, false));
    let entries: Vec<_> = expanded
        .as_ref()
        .unwrap_or(&device.caps_entries)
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
    // Only an unspelled width needs the family-wide ladder. A known size with
    // no preset in its range must not borrow another size's rate.
    let scoped: Vec<_> = entries
        .iter()
        .copied()
        .filter(|entry| entry.width.zip(entry.height) == Some(geometry))
        .collect();
    let advertised = if scoped.is_empty() { entries } else { scoped };
    let ceiling = rate_value(requested_rate.fraction());
    let framerate = FRAMERATES_DESCENDING.into_iter().find(|candidate| {
        let candidate_value = rate_value(candidate.fraction());
        candidate_value.is_some_and(|value| ceiling.is_some_and(|limit| value <= limit))
            && advertised
                .iter()
                .flat_map(|entry| &entry.framerates)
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

/// V4L2 needs its listed MJPEG fraction. The H.26x plugin uses preset
/// fractions instead, even when V4L2 lists a shortened fraction.
pub(in crate::engine) fn listed_mode(
    device: &DiscoveredDevice,
    kind: &InputKind,
) -> Option<ExactMode> {
    let InputKind::Mjpeg {
        resolution: Some(resolution),
        framerate: Some(preset),
        ..
    } = kind
    else {
        return None;
    };
    let size = resolution.dims();
    let expanded = (!device.caps_details.is_empty()).then(|| expanded_entries(device, false));
    let entries = expanded.as_ref().unwrap_or(&device.caps_entries);
    let rates = entries
        .iter()
        .filter(|e| e.media_type == "image/jpeg" && e.width.zip(e.height) == Some(size))
        .flat_map(|e| &e.framerates);
    let mut listed = None;
    for text in rates {
        if text == preset.fraction() {
            return None; // The ordinary preset filter already matches.
        }
        if let Some(rate) = fraction(text) {
            let mode = ExactMode { size, rate };
            if framerate_from_wire(mode.fps()).ok() == Some(*preset) {
                listed.get_or_insert(mode);
            }
        }
    }
    listed
}

/// `session` for a backup that can use any rate it has, unless one is set.
pub(crate) fn at_any_rate(session: &Overrides) -> Overrides {
    Overrides {
        framerate: session.framerate.or(Some(Framerate::F60)),
        ..session.clone()
    }
}

/// The mode in which a backup without a preset within the session's opens. That is its largest size
/// within the session's, at its fastest rate within it. If all it has is larger or faster, it is the
/// nearest of those, and the picture is scaled down or loses frames. `None` if it lists no mode, so
/// its refusal stays visible. Without `bars` only a preset size counts: a picture of any other shape
/// would be stretched.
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
    let entries = expanded_entries(device, true);
    let modes = entries
        .iter()
        .filter(|entry| entry.media_type == media_type)
        .filter_map(|entry| Some((entry.width.zip(entry.height)?, &entry.framerates)))
        .filter(|(size, _)| bars || RESOLUTIONS_DESCENDING.iter().any(|r| r.dims() == *size))
        .flat_map(|(size, rates)| {
            let rates = rates.iter().filter_map(|rate| fraction(rate));
            rates.map(move |rate| ExactMode { size, rate })
        });
    let area = |mode: &ExactMode| mode.size.0 * mode.size.1;
    let (within, beyond): (Vec<_>, Vec<_>) = modes
        .partition(|mode| mode.size.0 <= max_w && mode.size.1 <= max_h && mode.fps() <= ceiling);
    let best = within
        .into_iter()
        .max_by(|a, b| area(a).cmp(&area(b)).then(a.fps().total_cmp(&b.fps())));
    // The least that is enough, else the most there is: first the size, then the rate.
    let nearest = |value: f64, enough: bool| (!enough, if enough { value } else { -value });
    let distance = |mode: &ExactMode| {
        let enough = mode.size.0 >= max_w && mode.size.1 >= max_h;
        let size = nearest(f64::from(area(mode)), enough);
        (size, nearest(mode.fps(), mode.fps() >= ceiling))
    };
    best.or_else(|| {
        beyond.into_iter().min_by(|a, b| {
            let (a, b) = (distance(a), distance(b));
            a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
        })
    })
}

/// Recover the nearest 100 ns camera interval from V4L2's shortened fraction.
/// Only named rates tolerate one tick of rounding. Others need the exact interval.
pub(super) fn plugin_rate((num, den): (u32, u32)) -> (u32, u32) {
    const SECOND: u32 = 10_000_000;
    let ticks = u64::from(SECOND) * u64::from(den);
    let rounded = (ticks + u64::from(num) / 2) / u64::from(num);
    let Ok(interval @ 1..=SECOND) = u32::try_from(rounded) else {
        return (num, den);
    };
    let whole = (SECOND + interval / 2) / interval;
    if whole <= 1000 && (interval * whole).abs_diff(SECOND) <= whole {
        return (whole, 1);
    }
    for name in [24_000, 30_000, 60_000, 120_000] {
        let error = (u64::from(interval) * u64::from(name)).abs_diff(u64::from(SECOND) * 1001);
        if error <= u64::from(name) {
            return (name, 1001);
        }
    }
    (SECOND, interval)
}

/// Whether `device` lists modes, but none of `size`, or none of it at `rate` if that is given. A width
/// given only as a range can be any. A camera with only 4:3 sizes lacks no size with `bars`: it opens
/// at one of its own, whatever is set.
pub(crate) fn lacks_mode(
    device: &DiscoveredDevice,
    media_type: &str,
    size: Resolution,
    rate: Option<Framerate>,
    bars: bool,
) -> bool {
    let (width, height) = size.dims();
    let device = &spelled_out(device);
    let any_size = bars && lacks_standard_sizes(device, media_type);
    let entries = device.caps_entries.iter();
    let mut modes = entries
        .filter(|entry| entry.media_type == media_type)
        .peekable();
    modes.peek().is_some()
        && !modes.any(|entry| {
            let is_size =
                entry.width.is_none_or(|w| w == width) && entry.height.is_none_or(|h| h == height);
            let mut rates = entry.framerates.iter().filter_map(|own| rate_value(own));
            (any_size || is_size)
                && rate
                    .is_none_or(|rate| rates.any(|own| framerate_from_wire(own).ok() == Some(rate)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_core::sources::{CapsEntry, DeviceKind};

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

    /// A backup in a 720p stream with 30 fps.
    #[test]
    fn a_backup_with_only_larger_or_faster_modes_opens_at_the_nearest() {
        let (hd, full, quad) = ((1280, 720), (1920, 1080), (2560, 1440));
        let (vga, large) = ((640, 480), (1440, 1080));
        let opens = |modes: &[((u32, u32), &str)]| {
            let mode = |&((w, h), rate): &(_, &str)| {
                CapsEntry::new("image/jpeg").dims(w, h).framerate(rate)
            };
            let camera = camera(modes.iter().map(mode).collect());
            let session = session(Resolution::P720, Framerate::F30);
            let mode = best_own_mode(&camera, "image/jpeg", &session, true)?;
            Some((mode.size, mode.rate.0))
        };
        assert_eq!(opens(&[(full, "30/1")]), Some((full, 30)));
        assert_eq!(opens(&[(hd, "60/1")]), Some((hd, 60)));
        assert_eq!(opens(&[(large, "30/1")]), Some((large, 30)));
        assert_eq!(opens(&[(quad, "30/1"), (full, "30/1")]), Some((full, 30)));
        assert_eq!(opens(&[(full, "30/1"), (hd, "60/1")]), Some((hd, 60)));
        // Neither a small picture nor a slow one, if the camera has a better mode.
        assert_eq!(opens(&[(vga, "60/1"), (full, "30/1")]), Some((full, 30)));
        assert_eq!(opens(&[(full, "5/1"), (full, "60/1")]), Some((full, 60)));
        assert_eq!(opens(&[(full, "5/1"), (full, "15/1")]), Some((full, 15)));
        // One within the stream's still comes first, and a preset there is opened as before.
        assert_eq!(opens(&[(full, "30/1"), (vga, "15/1")]), Some((vga, 15)));
        assert_eq!(opens(&[(full, "30/1"), (hd, "30/1")]), None);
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
        for (camera, bars, own, lacks) in [
            (&four_by_three, true, Some((960, 720)), false),
            (&four_by_three, false, None, true),
            (&mixed, true, Some((640, 480)), true),
            (&mixed, false, Some((1920, 1080)), true),
            (&slow, true, Some((1280, 720)), false),
            (&slow, false, Some((1280, 720)), false),
        ] {
            let case = format!("{:?}, bars {bars}", camera.caps_entries);
            let mode = best_own_mode(camera, JPEG, &session, bars);
            assert_eq!(mode.map(|mode| mode.size), own, "{case}");
            let lacks_it = lacks_mode(camera, JPEG, Resolution::P720, None, bars);
            assert_eq!(lacks_it, lacks, "{case}");
        }
    }

    /// Some drivers give only the lowest and the highest rate. The camera can send any between them.
    #[test]
    fn a_range_of_rates_holds_every_rate_between_its_ends() {
        const JPEG: &str = "image/jpeg";
        gstreamer::init().unwrap();
        let ranged = |(w, h), rates: &str| {
            let caps = format!("{JPEG},width={w},height={h},framerate=[{rates}]");
            let caps: gstreamer::Caps = caps.parse().unwrap();
            DiscoveredDevice::video("camera", "Camera").with_probed_caps(&caps)
        };
        let (hd, full) = ((1280, 720), (1920, 1080));
        let f30 = Some(Framerate::F30);
        for (size, rates, own, lacks_the_rate) in [
            (hd, "5/1,60/1", None, false),
            (hd, "0/1,2147483647/1", None, false),
            (hd, "50/1,60/1", Some((50, 1)), true),
            (full, "5/1,60/1", Some((30, 1)), false),
            (full, "0/1,2147483647/1", Some((30, 1)), false),
        ] {
            let case = format!("{size:?} at {rates}");
            let camera = ranged(size, rates);
            let session = session(Resolution::P720, Framerate::F30);
            let mode = best_own_mode(&camera, JPEG, &session, true);
            let own = own.map(|rate| ExactMode { size, rate });
            assert_eq!(mode, own, "{case}");
            let set = if size == hd {
                Resolution::P720
            } else {
                Resolution::P1080
            };
            let lacks = lacks_mode(&camera, JPEG, set, f30, true);
            assert_eq!(lacks, lacks_the_rate, "{case}");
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
