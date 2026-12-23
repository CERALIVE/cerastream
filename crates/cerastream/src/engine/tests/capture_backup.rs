use super::*;
use std::sync::atomic::AtomicUsize;

fn hdmi() -> DiscoveredDevice {
    let mut device = camera("hdmi", "video/x-raw");
    device.platform_hints.driver = Some("rk_hdmirx".into());
    device
}

fn pocket() -> DiscoveredDevice {
    let entries = ["video/x-h264", "image/jpeg"]
        .into_iter()
        .flat_map(|media| {
            [
                (1280, 720),
                (1920, 1080),
                (720, 1280),
                (1080, 1920),
                (3840, 2160),
            ]
            .map(|(w, h)| {
                CapsEntry::new(media)
                    .dims(w, h)
                    .framerate("30/1")
                    .framerate("25/1")
            })
        })
        .collect();
    DiscoveredDevice::video("Pocket", "usb").with_caps_entries(entries)
}

fn assert_codec(matrix: &Matrix, codec: &str, held: bool) {
    let inner = matrix.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let leg = session.legs.iter().find(|leg| leg.id == "usb").unwrap();
    assert_eq!(leg.held_device.is_some(), held);
    assert_eq!(session.rebind.as_ref().unwrap().codecs["usb"], codec);
}

#[test]
fn renumbered_spare_rejoins_again_at_the_original_ceiling() {
    use cerastream_core::graph::Framerate;

    gst::init().unwrap();
    let spare = |id: &str, rate: &str| {
        let entry = CapsEntry::new("image/jpeg").dims(852, 480).framerate(rate);
        let mut device = DiscoveredDevice::video("spare", id).with_caps_entries(vec![entry]);
        device.serial = Some("same-camera".into());
        device
    };
    let opens = Arc::new(AtomicUsize::new(0));
    let count = opens.clone();
    let mut matrix = Matrix::streaming_probed(
        SERIAL.lock(),
        Engine::new(Config::default(), HardwareKind::Generic),
        vec![hdmi(), spare("old", "60/1")],
        "hdmi",
        move |id| {
            if id == "new" {
                count.fetch_add(1, Ordering::Relaxed);
            }
            true
        },
    );
    matrix.checkpoint(CaptureState::Degraded, "hdmi", &["old"]);
    for (lost, rate, expected, attempts) in [
        ("old", "25/1", Framerate::F25, 1),
        ("new", "30/1", Framerate::F30, 2),
    ] {
        matrix.registry(vec![hdmi()]);
        matrix.checkpoint(CaptureState::Degraded, "hdmi", &[lost]);
        matrix.registry(vec![hdmi(), spare("new", rate)]);
        assert_eq!(opens.load(Ordering::Relaxed), attempts);
        matrix.checkpoint(CaptureState::Normal, "hdmi", &[]);
        let inner = matrix.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(session.switch_target_pad("new").is_some());
        let leg = session.legs.iter().find(|leg| leg.id == "new").unwrap();
        assert_eq!(leg.source_mode.unwrap().framerate, expected);
    }
}

#[test]
fn mixed_rate_list_still_probes_but_discrete_sixty_does_not() {
    gst::init().unwrap();
    let usb = |rates: &str| {
        let text = format!("image/jpeg,width=852,height=480,framerate=(fraction){rates}");
        pocket().with_probed_caps(&gst::Caps::from_str(&text).unwrap())
    };
    let opens = Arc::new(AtomicUsize::new(0));
    let count = opens.clone();
    let mut matrix = Matrix::streaming_probed(
        SERIAL.lock(),
        Engine::new(Config::default(), HardwareKind::Generic),
        vec![hdmi(), usb("60/1")],
        "hdmi",
        move |id| {
            if id == "usb" {
                count.fetch_add(1, Ordering::Relaxed);
            }
            true
        },
    );
    matrix.checkpoint(CaptureState::Degraded, "hdmi", &["usb"]);
    assert_eq!(opens.load(Ordering::Relaxed), 0);
    matrix.registry(vec![hdmi(), usb("{60/1,50/1}")]);
    assert_eq!(opens.load(Ordering::Relaxed), 0);
    matrix.registry(vec![hdmi(), usb("{60/1,[25/1,30/1]}")]);
    assert_eq!(opens.load(Ordering::Relaxed), 1);
    matrix.checkpoint(CaptureState::Normal, "hdmi", &[]);
    drop(matrix);

    let mut mixed = Matrix::streaming(vec![hdmi(), usb("<60/1,[25/1,30/1]>")], "hdmi");
    mixed.checkpoint(CaptureState::Normal, "hdmi", &[]);
}

#[test]
fn impossible_backup_stays_unopened_until_a_fitting_mode_arrives() {
    gst::init().unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicBool::new(false));
    let count = opens.clone();
    let playable = ready.clone();
    let mut matrix = Matrix::streaming_probed(
        SERIAL.lock(),
        Engine::new(Config::default(), HardwareKind::Generic),
        vec![hdmi(), pocket()],
        "hdmi",
        move |id| {
            if id == "usb" {
                count.fetch_add(1, Ordering::Relaxed);
                return playable.load(Ordering::Relaxed);
            }
            true
        },
    );
    matrix.checkpoint(CaptureState::Degraded, "hdmi", &["usb"]);
    let (start, clock) = matrix.clock();
    for ms in [0, 500, 1000, 1500, 2000, 4000, 8000, 16000, 32000] {
        matrix.tick_at(start, &clock, ms);
    }
    matrix.checkpoint(CaptureState::Degraded, "hdmi", &["usb"]);
    assert_eq!(opens.load(Ordering::Relaxed), 0);
    assert!(matrix
        .engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .switch_target_pad("usb")
        .is_none());

    ready.store(true, Ordering::Relaxed);
    let mut entries = pocket().caps_entries;
    entries.push(
        CapsEntry::new("image/jpeg")
            .dims(852, 480)
            .framerate("25/1"),
    );
    matrix.registry(vec![hdmi(), pocket().with_caps_entries(entries)]);
    matrix.checkpoint(CaptureState::Normal, "hdmi", &[]);
    assert_eq!(opens.load(Ordering::Relaxed), 1);
    assert_codec(&matrix, "mjpeg", false);
}

#[test]
fn auto_backup_uses_a_fitting_family_but_selection_keeps_its_codec() {
    let mut entries = pocket().caps_entries;
    entries.push(
        CapsEntry::new("image/jpeg")
            .dims(852, 480)
            .framerate("30/1"),
    );
    let usb = pocket().with_caps_entries(entries);
    for (selected, codec, held) in [("hdmi", "mjpeg", false), ("usb", "h264", true)] {
        let mut matrix = Matrix::streaming(vec![hdmi(), usb.clone()], selected);
        matrix.checkpoint(CaptureState::Normal, selected, &[]);
        assert_codec(&matrix, codec, held);
    }
}

#[test]
fn uncertain_backup_inventory_still_probes() {
    gst::init().unwrap();
    let media = "video/x-h264";
    let ranged = pocket().with_probed_caps(
        &gst::Caps::from_str(
            "video/x-h264,width=(int)[320,1920],height=(int)[240,1080],framerate=30/1",
        )
        .unwrap(),
    );
    for usb in [
        DiscoveredDevice::video("Pocket", "usb").with_caps(pocket().caps_summary),
        pocket().with_caps_entries(vec![CapsEntry::new(media).dims(852, 480)]),
        pocket().with_caps_entries(vec![CapsEntry::new(media).framerate("30/1")]),
        pocket().with_caps_entries(vec![CapsEntry::new(media).dims(852, 480).framerate("0/1")]),
        ranged,
    ] {
        let mut matrix = Matrix::streaming(vec![hdmi(), usb], "hdmi");
        matrix.checkpoint(CaptureState::Normal, "hdmi", &[]);
        assert_codec(&matrix, "h264", true);
    }
}

#[test]
fn backup_caps_follow_the_request_and_never_mix_family_rates() {
    use crate::engine::capture::{capture_leg_spec, CaptureIntent, CaptureLegBuild};
    use crate::engine::devices::CaptureFamily;
    use crate::engine::platform_plan::PlatformPlan;
    use cerastream_core::graph::{Framerate, Overrides, Resolution, Role, VideoCodec};
    use cerastream_ipc::error::CaptureCause;

    gst::init().unwrap();
    let mut request = Overrides {
        resolution: Some(Resolution::P480),
        framerate: Some(Framerate::F5994),
        ..Default::default()
    };
    let plan = PlatformPlan::new(HardwareKind::Generic);
    let caps = |device: &DiscoveredDevice, selected, overrides: &Overrides| {
        let build = CaptureLegBuild {
            out_caps: "video/x-raw,format=I420,width=852,height=480,framerate=60000/1001",
            intent: CaptureIntent::Auto,
            selected: Some(selected),
            overrides,
            plan,
            video: VideoCodec::X264,
            input_mode: Some(CaptureFamily::UvcH264),
        };
        let (adjusted, _) = build.probe_device(device, selected == device.id)?;
        let spec = capture_leg_spec(
            &CaptureLegBuild {
                overrides: &adjusted,
                ..build
            },
            device,
        )
        .unwrap();
        let source = spec.role_index(Role::VideoSource).unwrap();
        let filter = spec.links.iter().find(|l| l.from == source).unwrap().to;
        Ok(spec.elements[filter]
            .prop_value("caps")
            .unwrap()
            .to_string())
    };
    let mut device = pocket();
    assert_eq!(
        caps(&device, "hdmi", &request),
        Err(CaptureCause::UnsupportedFormat)
    );
    let mut entries = device.caps_entries.clone();
    entries.push(
        CapsEntry::new("video/x-h264")
            .dims(852, 480)
            .framerate("60/1"),
    );
    entries.push(
        CapsEntry::new("image/jpeg")
            .dims(852, 480)
            .framerate("25/1"),
    );
    device = device.with_caps_entries(entries);
    assert_eq!(
        caps(&device, "hdmi", &request).unwrap(),
        "image/jpeg,width=852,height=480,framerate=25/1"
    );
    assert_eq!(
        caps(&device, "usb", &request).unwrap(),
        "video/x-h264,width=852,height=480,framerate=60000/1001"
    );
    request.resolution = Some(Resolution::P720);
    assert_eq!(
        caps(&device, "hdmi", &request).unwrap(),
        "video/x-h264,width=1280,height=720,framerate=30/1"
    );
    request.resolution = Some(Resolution::P1080);
    device = device.with_caps_entries(vec![
        CapsEntry::new("video/x-h264")
            .dims(1920, 1080)
            .framerate("60/1"),
        CapsEntry::new("video/x-h264")
            .dims(1280, 720)
            .framerate("30/1"),
    ]);
    assert_eq!(
        caps(&device, "hdmi", &request).unwrap(),
        "video/x-h264,width=1280,height=720,framerate=30/1"
    );
}
