use super::*;
use crate::engine::{capture::CaptureLegBuild, held_devices::leg_input_kind};
use cerastream_core::sources::SourceSpec;

// Check the actual source filter before letting the synthetic leg send frames.
fn accepts(build: &CaptureLegBuild<'_>, device: &DiscoveredDevice) -> bool {
    let source = SourceSpec::build(leg_input_kind(build, device).unwrap());
    let caps = source
        .elements
        .iter()
        .flat_map(|element| &element.props)
        .find(|(key, _)| key == "caps")
        .expect("compressed source caps");
    let supported = device.caps_entries.iter().any(|row| {
        row.framerates.iter().any(|fps| {
            caps.1
                == format!(
                    "{},width={},height={},framerate={fps}",
                    row.media_type,
                    row.width.unwrap(),
                    row.height.unwrap()
                )
        })
    });
    assert!(
        device.id != "rear" || supported,
        "backup exceeded its limit: {caps:?}"
    );
    if device.serial.as_deref() == Some("original") {
        assert_eq!(
            caps.1,
            format!(
                "{},width=1920,height=1080,framerate=30/1",
                device.caps_entries[0].media_type
            ),
            "primary request at {}",
            device.id
        );
    }
    supported
}

#[derive(Clone, Copy, PartialEq)]
enum Return {
    Smaller,
    Slower,
    Twice,
    Reused,
}

async fn restore(media: &str, case: Return) {
    gst::init().unwrap();
    let fixture = Fixture::new();
    let mut engine = fixture.routed_engine(AudioBackend::Alsa);
    fixture.set_transport(&mut engine, Arc::new(StubTransport));
    engine.test_source_probe = Some(accepts);
    engine.set_test_leg_realizer(Arc::new(playable));
    let engine = Arc::new(engine);
    let (limit, size, fps) = if case == Return::Slower {
        (
            CapsEntry::new(media).dims(1920, 1080).framerate("25/1"),
            "1080x1920",
            25.0,
        )
    } else {
        (
            CapsEntry::new(media).dims(1280, 720).framerate("30/1"),
            "720x1280",
            30.0,
        )
    };
    let rear = DiscoveredDevice::video("rear", "rear").with_caps_entries(vec![limit.clone()]);
    let mut modes = vec![CapsEntry::new(media).dims(1920, 1080).framerate("30/1")];
    if matches!(case, Return::Twice | Return::Reused) {
        // A second available mode is not permission to change the request.
        modes.push(limit);
    }
    let front = |id: &str, serial: &str| {
        let mut d = DiscoveredDevice::video(id, id).with_caps_entries(modes.clone());
        d.serial = Some(serial.into());
        d
    };
    let list = |camera| {
        *engine.device_registry_guard() = registry_with_devices(vec![camera, rear.clone()]);
    };
    list(front("front", "original"));
    engine
        .start(
            serde_json::from_value(serde_json::json!({
                "pipeline":"auto","input_id":"front","picture_shape":"vertical",
                "resolution":"1920x1080","framerate":30,"video_passthrough":"off",
                "failover_rate_policy":"adapt","audio":{"mode":"none"},
                "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
                "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let lose = |id| {
        *engine.device_registry_guard() = registry_with_devices(vec![rear.clone()]);
        unplug(&engine, id);
    };
    lose("front");
    let since = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .automatic_failover
        .as_ref()
        .unwrap()
        .since;
    engine.rate_adapt_tick_at(since + Duration::from_secs(5));
    run_pending(&engine).await;
    let encode = || {
        engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .active_encode()
    };
    assert_eq!(encode().active_input.as_deref(), Some("rear"));
    assert_eq!(encode().resolution, size);
    assert_eq!(encode().framerate, fps);

    let clock = test_clock(&engine);
    if case == Return::Reused {
        list(front("front", "other"));
        engine.capture_rebind_tick();
        engine.rate_adapt_tick_at(*clock.lock() + Duration::from_secs(3));
        assert!(
            engine.inner.lock().intent.pending.is_none(),
            "restored a replacement"
        );
    }
    if case == Return::Twice {
        list(front("second", "original"));
        engine.capture_rebind_tick();
        assert_eq!(on_air(&engine), air("rear", size, &["rear", "second"]));
        *clock.lock() += Duration::from_secs(2);
        lose("second");
    }
    let id = match case {
        Return::Twice | Return::Reused => "third",
        Return::Smaller | Return::Slower => "front",
    };
    list(front(id, "original"));
    engine.capture_rebind_tick();
    assert_eq!(on_air(&engine), air("rear", size, &["rear", id]));
    let returned = *clock.lock();
    engine.rate_adapt_tick_at(returned + Duration::from_millis(2999));
    assert!(engine.inner.lock().intent.pending.is_none());
    engine.rate_adapt_tick_at(returned + Duration::from_millis(3000));
    assert_eq!(
        engine.inner.lock().intent.pending.as_ref().unwrap().kind,
        TransitionKind::Restore
    );
    if case == Return::Reused {
        // Discovery can replace a row while Restore is queued, before the
        // rebind tick has observed a loss. Do not retire the working graph.
        let generation = engine.inner.lock().counter;
        list(front(id, "other"));
        run_pending(&engine).await;
        assert_eq!(engine.inner.lock().counter, generation);
        assert_eq!(encode().active_input.as_deref(), Some("rear"));
        list(front(id, "original"));
        engine.rate_adapt_tick_at(returned + Duration::from_secs(4));
    }
    run_pending(&engine).await;
    let restored = encode();
    engine.stop(None).await.unwrap();
    assert_eq!(restored.active_input.as_deref(), Some(id));
    assert_eq!(restored.resolution, "1080x1920");
    assert_eq!(restored.framerate, 30.0);
    assert!(restored.capture.unwrap().suspension.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_size_only_primary_returns_from_720p() {
    for media in ["image/jpeg", "video/x-h264"] {
        restore(media, Return::Smaller).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_rate_only_primary_returns_from_25fps() {
    for media in ["video/x-h264", "image/jpeg"] {
        restore(media, Return::Slower).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_follows_two_moves_and_restarts_dwell() {
    restore("image/jpeg", Return::Twice).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_on_original_node_cannot_claim_restore() {
    restore("image/jpeg", Return::Reused).await;
}
