use super::{bench, in_own_process, PlatformPlan};
use crate::engine::capture::{capture_leg_spec, orientation, CaptureIntent, CaptureLegBuild};
use cerastream_core::graph::{Framerate, Overrides, Resolution, VideoCodec};
use cerastream_core::sources::CapsEntry;
use cerastream_hal::HardwareKind;

fn check_inset(size: (u32, u32), listed: &str, expected: &str, rate: Option<Framerate>) {
    let root = tempfile::tempdir().unwrap();
    let device = bench(root.path());
    let session = Overrides {
        resolution: Some(Resolution::P1080),
        framerate: rate,
        ..Overrides::default()
    };
    let route = CaptureLegBuild {
        out_caps: "video/x-raw,format=I420,width=1920,height=1080,framerate=30/1",
        intent: CaptureIntent::Auto,
        selected: None,
        overrides: &session,
        plan: PlatformPlan::new(HardwareKind::Generic),
        video: VideoCodec::X264,
        input_mode: None,
    };
    let (w, h) = size;
    for media in ["video/x-h264", "video/x-h265"] {
        let entry = CapsEntry::new(media).dims(w, h).framerate(listed);
        let camera = device.clone().with_caps_entries(vec![entry]);
        let build = route.secondary_build(&camera);
        let leg = build.leg_build();
        if rate.is_none() {
            // Without USB identity and a plugin verdict the fallback would hide this path.
            let kind = crate::engine::held_devices::leg_input_kind(&leg, &camera).unwrap();
            let own = orientation::own_mode(leg.plan.kind, &camera, &kind, leg.overrides).unwrap();
            assert_eq!(own.size, size);
            assert_eq!(format!("{}/{}", own.rate.0, own.rate.1), listed);
        }
        let graph = capture_leg_spec(&leg, &camera).unwrap();
        let caps = format!("{media},width={w},height={h},framerate={expected}");
        assert_eq!(
            graph.elements.iter().find_map(|e| e.prop_value("caps")),
            Some(caps.as_str()),
            "{media} lists {listed}"
        );
    }
}

#[test]
fn four_by_three_inset_uses_broadcast_rate() {
    if in_own_process(module_path!(), "four_by_three_inset_uses_broadcast_rate") {
        check_inset((640, 480), "2997/100", "30000/1001", None);
        check_inset((640, 480), "7013/117", "60000/1001", None);
    }
}

#[test]
fn hd_inset_uses_film_rate() {
    if in_own_process(module_path!(), "hd_inset_uses_film_rate") {
        check_inset((1280, 720), "27021/1127", "24000/1001", None);
    }
}

#[test]
fn inset_uses_high_broadcast_rate() {
    if in_own_process(module_path!(), "inset_uses_high_broadcast_rate") {
        check_inset((640, 480), "2997/25", "120000/1001", None);
    }
}

#[test]
fn slow_inset_requests_the_exact_camera_interval() {
    if in_own_process(
        module_path!(),
        "slow_inset_requests_the_exact_camera_interval",
    ) {
        check_inset(
            (1280, 720),
            "15/2",
            "10000000/1333333",
            Some(Framerate::F30),
        );
    }
}
