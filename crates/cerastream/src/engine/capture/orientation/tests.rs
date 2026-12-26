use super::*;
use cerastream_core::{graph::Resolution::*, sources::CapsEntry};
use Framerate::*;

const AVC: &str = "video/x-h264";
const JPEG: &str = "image/jpeg";
fn camera(entries: Vec<CapsEntry>) -> DiscoveredDevice {
    DiscoveredDevice::video("Camera", "/dev/video7").with_caps_entries(entries)
}
fn pref(media: &'static str, portrait: bool) -> CameraPreference {
    CameraPreference {
        opened: None,
        id: "/dev/video7".into(),
        identity: None,
        media: Some(media),
        portrait,
        default_size: P1080,
        resolution: None,
        framerate: None,
    }
}
fn axes(size: Option<cerastream_core::graph::Resolution>, fps: Option<Framerate>) -> Overrides {
    Overrides {
        resolution: size,
        framerate: fps,
        ..Default::default()
    }
}
fn entry(media: &str, w: u32, h: u32, rate: &str) -> CapsEntry {
    CapsEntry::new(media).dims(w, h).framerate(rate)
}
fn at(size: (u32, u32), fps: u32) -> ExactMode {
    ExactMode {
        size,
        rate: (fps, 1),
    }
}

#[test]
fn orientation_matrix_honors_both_ceilings_and_omitted_axes() {
    for mask in 0..4 {
        let mut entries = vec![];
        if mask & 1 != 0 {
            entries.push(entry(JPEG, 1280, 720, "30/1"));
        }
        if mask & 2 != 0 {
            entries.push(entry(JPEG, 1080, 1920, "30/1"));
        }
        let d = camera(entries);
        for portrait in [false, true] {
            for res in [
                None,
                Some(P480),
                Some(P720),
                Some(P1080),
                Some(P1440),
                Some(P2160),
            ] {
                for fps in [
                    None,
                    Some(F25),
                    Some(F2997),
                    Some(F30),
                    Some(F50),
                    Some(F5994),
                    Some(F60),
                ] {
                    let result = choose(&d, JPEG, &pref(JPEG, portrait), &axes(res, fps), |_| {
                        DeliverableModes::Unknown
                    });
                    let eligible = !matches!(fps, Some(F25 | F2997))
                        && res != Some(P480)
                        && if portrait {
                            mask & 2 != 0 && res != Some(P720)
                        } else {
                            mask & 1 != 0
                        };
                    if eligible {
                        assert_eq!(
                            result.unwrap(),
                            at(if portrait { (1080, 1920) } else { (1280, 720) }, 30)
                        );
                    } else {
                        assert!(
                            matches!(result, Err(Unavailable)),
                            "{mask} {portrait} {res:?} {fps:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn orientation_pocket_filters_the_plugin_answer_before_ranking_each_family() {
    let d = camera(vec![
        entry(AVC, 3840, 2160, "60/1")
            .framerate("50/1")
            .framerate("30/1"),
        entry(AVC, 1080, 1920, "30/1"),
        entry(JPEG, 720, 1280, "50/1"),
    ]);
    let verdict = |_: &DiscoveredDevice| {
        DeliverableModes::accepted(
            &[AVC],
            vec![
                entry(AVC, 3840, 2160, "30/1"),
                entry(AVC, 1080, 1920, "30/1"),
                entry(AVC, 2160, 3840, "30/1"),
            ],
        )
    };
    for fps in [F30, F50, F60] {
        let request = axes(Some(P2160), Some(fps));
        for (portrait, size) in [(true, (1080, 1920)), (false, (3840, 2160))] {
            let mode = choose(&d, AVC, &pref(AVC, portrait), &request, verdict).unwrap();
            assert_eq!(mode, at(size, 30));
            assert_eq!(
                matches_output(mode, (3840, 2160), fps),
                !portrait && fps == F30
            );
        }
    }
    let r = axes(Some(P2160), Some(F60));
    assert_eq!(
        choose(&d, JPEG, &pref(JPEG, true), &r, verdict).unwrap(),
        at((720, 1280), 50)
    );
    for answer in [
        DeliverableModes::Unknown,
        DeliverableModes::accepted(&[AVC], vec![]),
    ] {
        assert!(matches!(
            choose(&d, AVC, &pref(AVC, false), &r, |_| answer.clone()),
            Err(Unavailable)
        ));
    }
}

#[test]
fn orientation_ranks_complete_tuples_by_tier_area_width_then_rate() {
    let pick = |rows: &[(u32, u32, &str)], request: Overrides| {
        let d = camera(rows.iter().map(|&(w, h, r)| entry(JPEG, w, h, r)).collect());
        choose(&d, JPEG, &pref(JPEG, false), &request, |_| {
            DeliverableModes::Unknown
        })
        .unwrap()
    };
    let hd = axes(Some(P1080), Some(F30));
    assert_eq!(
        pick(&[(1920, 1080, "60/1"), (1280, 720, "30/1")], hd.clone()),
        at((1280, 720), 30)
    );
    assert_eq!(
        pick(&[(1080, 1080, "30/1")], hd.clone()),
        at((1080, 1080), 30)
    );
    let rows = [
        (1440, 1080, "25/1"),
        (1440, 1080, "30/1"),
        (1440, 1080, "60/1"),
        (1920, 1200, "30/1"),
    ];
    assert_eq!(pick(&rows, Overrides::default()), at((1440, 1080), 30));
    assert_eq!(pick(&rows, axes(None, Some(F60))), at((1440, 1080), 60));
    assert_eq!(pick(&rows, axes(Some(P1440), None)), at((1920, 1200), 30));
    assert_eq!(
        pick(&[(1440, 1080, "30/1"), (1620, 960, "25/1")], hd),
        at((1620, 960), 25)
    );
}

#[test]
fn own_size_serves_the_tier_its_lines_reach_at_the_rate_that_is_set() {
    let own = |rows: &[(u32, u32, &str)], size, fps| {
        let d = camera(rows.iter().map(|&(w, h, r)| entry(JPEG, w, h, r)).collect());
        own_size(&d, JPEG, &axes(Some(size), fps), |_| {
            DeliverableModes::Unknown
        })
    };
    let old = [
        (640, 480, "30/1"),
        (800, 600, "30/1"),
        (1280, 960, "30/1"),
        (1600, 1200, "30/1"),
        (1600, 1200, "15/1"),
    ];
    for (size, opened) in [
        (P480, (800, 600)),
        (P720, (1280, 960)),
        (P1080, (1600, 1200)),
        (P2160, (1600, 1200)),
    ] {
        assert_eq!(own(&old, size, Some(F30)), Some(at(opened, 30)));
        assert_eq!(own(&old, size, None), Some(at(opened, 30)));
    }
    assert_eq!(own(&old, P1080, Some(F25)), None);
    let slow = [(1600, 1200, "15/1"), (640, 480, "30/1")];
    assert_eq!(own(&slow, P1080, Some(F30)), Some(at((640, 480), 30)));

    let large = [(2592, 1944, "30/1"), (1440, 1080, "30/1")];
    assert_eq!(own(&large, P480, Some(F30)), Some(at((1440, 1080), 30)));
    let small = [(320, 240, "30/1")];
    assert_eq!(own(&small, P480, Some(F30)), Some(at((320, 240), 30)));

    let rounded = [(1440, 1080, "10000000/166833")];
    assert_eq!(
        own(&rounded, P1080, Some(F5994)),
        Some(ExactMode {
            size: (1440, 1080),
            rate: (10_000_000, 166_833)
        })
    );
}

#[test]
fn own_size_is_only_for_a_camera_without_any_standard_size() {
    let hd = axes(Some(P1080), Some(F30));
    let own = |rows, media: &str, request: &Overrides, answer: DeliverableModes| {
        own_size(&camera(rows), media, request, |_| answer.clone())
    };
    let unknown = || DeliverableModes::Unknown;
    let four_by_three = |media| vec![entry(media, 1440, 1080, "30/1")];
    let mut standard = four_by_three(JPEG);
    standard.push(entry(JPEG, 1280, 720, "25/1"));
    assert_eq!(own(standard, JPEG, &hd, unknown()), None);
    // A width list may hold a standard size, as on the BRIO.
    let mut list = four_by_three(JPEG);
    list.push(CapsEntry {
        width: None,
        ..entry(JPEG, 0, 2160, "30/1")
    });
    assert_eq!(own(list, JPEG, &hd, unknown()), None);
    assert_eq!(own(vec![], JPEG, &hd, unknown()), None);
    let unset = axes(None, Some(F30));
    assert_eq!(own(four_by_three(JPEG), JPEG, &unset, unknown()), None);

    // The sizes of the other format do not count.
    let mut both = four_by_three(AVC);
    both.push(entry(JPEG, 1920, 1080, "30/1"));
    let verdict = DeliverableModes::accepted(&[AVC], four_by_three(AVC));
    assert_eq!(
        own(both.clone(), AVC, &hd, verdict),
        Some(at((1440, 1080), 30))
    );
    assert_eq!(own(both.clone(), JPEG, &hd, unknown()), None);
    assert_eq!(own(both, AVC, &hd, unknown()), None);
}

#[test]
fn own_size_skips_a_standard_size_without_a_rate_that_can_be_set() {
    let own = |rows: &[(u32, u32, &str)], size, fps| {
        let d = camera(rows.iter().map(|&(w, h, r)| entry(JPEG, w, h, r)).collect());
        own_size(&d, JPEG, &axes(Some(size), fps), |_| {
            DeliverableModes::Unknown
        })
    };
    let slow = [(1920, 1080, "15/1"), (640, 480, "30/1")];
    assert_eq!(own(&slow, P480, Some(F30)), Some(at((640, 480), 30)));
    let film = [(1280, 720, "24/1"), (1600, 1200, "30/1")];
    assert_eq!(own(&film, P1080, Some(F30)), Some(at((1600, 1200), 30)));

    // With no rate set, the camera sends the size that is set at a rate of its own.
    assert_eq!(own(&slow, P1080, None), None);
    assert_eq!(own(&slow, P480, None), Some(at((640, 480), 30)));

    // One rate that can be set is enough, whichever is asked for.
    let normal = [
        (1920, 1080, "15/1"),
        (1920, 1080, "25/1"),
        (640, 480, "30/1"),
    ];
    assert_eq!(own(&normal, P480, Some(F30)), None);
}
