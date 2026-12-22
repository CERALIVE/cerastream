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
