use super::*;

struct HeldSend {
    entered: parking_lot::Mutex<Option<oneshot::Sender<()>>>,
    resume: parking_lot::Mutex<mpsc::Receiver<()>>,
    calls: AtomicUsize,
}

impl Transport for HeldSend {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }
    fn send(&self, _: &[u8]) -> Result<usize, TransportError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let entered = self.entered.lock().take();
        if let Some(entered) = entered {
            entered.send(()).unwrap();
            self.resume
                .lock()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        Err(TransportError::Send(-1))
    }
    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }
    fn stop(&self) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_real_rpc_closes_a_candidate_with_a_piece_in_flight() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let (mut observer, _) = observe(&server).await;
    let (entered, at_send) = oneshot::channel();
    let (resume, held) = mpsc::channel();
    let transport = Arc::new(HeldSend {
        entered: parking_lot::Mutex::new(Some(entered)),
        resume: parking_lot::Mutex::new(held),
        calls: AtomicUsize::new(0),
    });
    let tmp = tempfile::tempdir().unwrap();
    let spool = Arc::new(
        crate::spool::DiskSpool::open(
            tmp.path().to_owned(),
            crate::spool::SpoolBudget {
                max_bytes: 1 << 20,
                data_reserve_bytes: 0,
            },
        )
        .unwrap(),
    );
    engine.set_test_session_factory(Arc::new({
        let transport = transport.clone();
        let spool = spool.clone();
        move || {
            let mut session = Session::fake(transport.clone());
            session.spool = Some(spool.clone());
            session.egress.ring.push(&[0x47; 188], 0);
            session.egress.ring.push(&[0x47; 188], 1);
            Ok(session)
        }
    }));
    apply
        .send(
            "change-config",
            json!({"stream_id":stream,"resolution":"1280x720"}),
        )
        .await;
    timeout(Duration::from_secs(5), at_send)
        .await
        .unwrap()
        .unwrap();
    let finished = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .egress
        .finished
        .clone();
    stop.send("stop", json!({"attempt_id":stream,"cause":"operator"}))
        .await;
    until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
    resume.send(()).unwrap();
    assert_eq!(apply.next().await["result"]["reason"], "stopped");
    assert_eq!(stop.next().await["result"]["outcome"], "released");
    assert!(
        finished.load(Ordering::Acquire),
        "Stop returned before worker exit"
    );
    assert_eq!(transport.calls.load(Ordering::Relaxed), 1);
    assert_eq!(spool.spooled_bytes(), 0);
    assert!(!spool.is_engaged());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_during_layout_probe_preserves_the_old_link() {
    layout_replacement(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn review_cut_in_failed_live_attach_keeps_the_old_camera_link() {
    layout_replacement(true).await;
}

async fn layout_replacement(fail_live_attach: bool) {
    use crate::engine::capture::CaptureLegBuild;
    use crate::engine::capture_rebind::CaptureRebindCtx;
    use crate::engine::capture_resilience::OwnedCaptureLegBuild;
    use crate::engine::composition::CompositionSession;
    use crate::engine::start_attempt::LegacyStream;
    use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, NullSink};
    use gst::prelude::*;
    use gstreamer as gst;

    gst::init().unwrap();
    let engine = Arc::new(Engine::new(Config::default(), HardwareKind::Rk3588));
    let server = Server::new(engine.clone());
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let primary = DiscoveredDevice::video("primary", "/dev/video0");
    let old = DiscoveredDevice::video("secondary A", "/dev/video1");
    let new = DiscoveredDevice::video("secondary B", "/dev/video2");
    let mut registry = DeviceRegistry::with_debounce(Duration::ZERO, Arc::new(NullSink));
    let now = std::time::Instant::now();
    for camera in [&primary, &old, &new] {
        registry.observe_added(camera.clone(), now);
    }
    registry.flush(now);
    *engine.device_registry_guard() = registry;
    let mut params = race_start_params();
    params.pipeline = "auto".into();
    params.input_id = Some(primary.id.clone());
    let current = serde_json::from_value(json!({
        "secondary_input_id":old.id,"layout":"pip-top-right"
    }))
    .unwrap();
    params.composition = Some(current);
    let mut session = Session::fake(Arc::new(BuildTransport { fail: false }));
    let src = gst::ElementFactory::make("fakesrc").build().unwrap();
    let sink = if fail_live_attach {
        gst::ElementFactory::make("capsfilter")
            .property("caps", gst::Caps::builder("audio/x-raw").build())
            .build()
            .unwrap()
    } else {
        gst::ElementFactory::make("fakesink").build().unwrap()
    };
    session.pipeline.add_many([&src, &sink]).unwrap();
    src.link(&sink).unwrap();
    let old_pad = sink.static_pad("sink").unwrap();
    session.legs.push(crate::engine::Leg {
        id: old.id.clone(),
        sink_pad: old_pad.clone(),
        elements: vec![src],
        is_capture: true,
        held_device: None,
        source_mode: None,
    });
    let writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
    session.composition = Some(CompositionSession::fake(
        sink,
        primary.id,
        params.composition.clone().unwrap(),
        Arc::clone(&writes),
    ));
    let mut ctx = CaptureRebindCtx::fake_degraded_selected(&old.id);
    let resolved =
        crate::engine::session::resolve_session_encode(engine.platform, &params).unwrap();
    ctx.builds.insert(
        old.id.clone(),
        OwnedCaptureLegBuild::from_build(&CaptureLegBuild {
            out_caps: "video/x-raw",
            intent: resolved.intent,
            selected: Some(&old.id),
            overrides: &resolved.overrides,
            plan: engine.plan,
            video: resolved.video,
            input_mode: None,
        }),
    );
    session.rebind = Some(ctx);
    let owner = LegacyStream::new().unwrap();
    let stream = json!(owner.id);
    {
        let mut inner = engine.inner.lock();
        inner.state = StreamState::Streaming;
        inner.legacy_stream = Some(owner);
        inner.session = Some(session);
        inner.current_params = Some(params.clone());
        engine.publish_lifecycle(&inner, Event::status(StreamState::Streaming, false, None));
    }

    if fail_live_attach {
        use cerastream_core::graph::{ElementSpec, GraphSpec};
        let mut spec = GraphSpec::new();
        spec.push(ElementSpec::new("videotestsrc").prop("num-buffers", "1"));
        *engine.layout_test_spec.lock() = Some(spec);
        let reply = apply
            .call(
                "change-config",
                json!({"stream_id":stream,"attempt_id":"replacement",
            "composition":{"secondary_input_id":new.id,"layout":"pbp-left-right"}}),
            )
            .await;
        assert_eq!(reply["result"]["phase"], "reverted", "{reply}");
        let inner = engine.inner.lock();
        assert!(
            old_pad.is_linked(),
            "failed live attach disconnected the old camera: {reply}"
        );
        assert_eq!(inner.current_params.as_ref(), Some(&params));
        assert!(writes.lock().is_empty());
        return;
    }
    let (mut observer, _) = observe(&server).await;
    let (entered, in_probe) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    *engine.layout_probe_barrier.lock() = Some((entered, wait));
    apply
        .send(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"layout",
        "composition":{"secondary_input_id":new.id,"layout":"pbp-left-right"}}),
        )
        .await;
    timeout(Duration::from_secs(5), in_probe)
        .await
        .unwrap()
        .unwrap();
    stop.send(
        "stop",
        json!({"attempt_id":stream,"cause":"operator","discard_change":"layout"}),
    )
    .await;
    until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
    {
        let inner = engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        assert!(
            old_pad.is_linked(),
            "Stop during a detached probe lost the old source"
        );
        assert!(session.legs.iter().any(|leg| leg.id == old.id));
        assert!(!session.legs.iter().any(|leg| leg.id == new.id));
        assert_eq!(inner.current_params.as_ref(), Some(&params));
        assert!(writes.lock().is_empty());
    }
    resume.send(()).unwrap();
    assert_eq!(apply.next().await["result"]["reason"], "stopped");
    assert_eq!(stop.next().await["result"]["outcome"], "released");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_waits_for_detached_capture_before_preview_and_vacancy() {
    use gstreamer::prelude::*;

    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut control = Peer::connect(&server).await;
    let stream = start_scoped(&mut control).await;
    let (mut observer, _) = observe(&server).await;
    let capture = gstreamer::ElementFactory::make("fakesrc").build().unwrap();
    capture.set_state(gstreamer::State::Playing).unwrap();
    engine.kept_capture.retain(&capture);
    let released = engine.kept_capture.hold_job();
    let (opened, vacancy) = oneshot::channel();
    let opened = parking_lot::Mutex::new(Some(opened));
    let source = capture.clone();
    engine.preview_leg.set_idle_builder(Box::new(move |_| {
        let opened = opened.lock().take();
        if let Some(opened) = opened {
            opened.send(source.current_state()).unwrap();
        }
        crate::engine::IdleBuildOutcome::Failed(crate::engine::PreviewSourceFailure::DeviceBusy)
    }));
    engine.preview_leg_control().activate(Some("camera"));
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 0,
        ..ChangeDeadlines::PRODUCTION
    });
    let retiring = control
        .call("stop", json!({"attempt_id":stream,"cause":"operator"}))
        .await;
    assert_eq!(retiring["result"]["outcome"], "retiring", "{retiring}");
    assert_eq!(view(&server).await["vacant"], false);
    assert_eq!(capture.current_state(), gstreamer::State::Playing);
    drop(released);
    let settled = until_reaping(&engine, &mut observer, |frame| frame["vacant"] == true).await;
    assert_end(&settled, &stream, "released", "operator");
    let preview_at = vacancy.await.unwrap();
    capture.set_state(gstreamer::State::Null).unwrap();
    assert_eq!(preview_at, gstreamer::State::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_during_an_apply_build_never_applies_or_reverts() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let (mut observer, _) = observe(&server).await;
    let preview = engine.preview_leg.capture_geometry();
    let previous = preview.current();
    apply
        .send(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"held-apply",
        "resolution":"1280x720"}),
        )
        .await;
    entered(&gate).await;
    stop.send(
        "stop",
        json!({"attempt_id":stream,"cause":"operator",
        "discard_change":"held-apply"}),
    )
    .await;
    until(&mut observer, |frame| frame["stop_cause"] == "operator").await;
    gate.release.send(()).unwrap();
    let applied = apply.next().await;
    let stopped = stop.next().await;
    let end = view(&server).await;
    assert_eq!(applied["result"]["reason"], "stopped", "{applied}");
    assert_eq!(applied["result"]["phase"], "rollback_failed", "{applied}");
    assert_eq!(applied["result"]["attempt_id"], "held-apply", "{applied}");
    assert_eq!(stopped["result"]["outcome"], "released", "{stopped}");
    assert_end(&end, &stream, "released", "operator");
    assert_eq!(end["vacant"], true, "{end}");
    assert_eq!(preview.current(), previous);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_checks_discard_for_an_apply_claimed_after_rpc_entry() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let preview = engine.preview_leg.capture_geometry();
    let previous = preview.current();
    let (enter, entered) = oneshot::channel();
    let (resume, hold) = oneshot::channel();
    *engine.stop_match_barrier.lock() = Some((enter, hold));
    stop.send(
        "stop",
        json!({"attempt_id":stream,"cause":"operator","discard_change":"late-claim"}),
    )
    .await;
    timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    let result = apply
        .call(
            "change-config",
            json!({"stream_id":stream,
        "attempt_id":"late-claim","resolution":"1280x720"}),
        )
        .await;
    assert_eq!(result["result"]["phase"], "applied", "{result}");
    assert_ne!(preview.current(), previous);
    resume.send(()).unwrap();
    assert_eq!(stop.next().await["result"]["outcome"], "released");
    assert_eq!(
        preview.current(),
        previous,
        "discard was evaluated before the Apply registered"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_during_capture_rebuild_ends_the_original_stream() {
    let (engine, server, gate) = gated_setup(2, &[]);
    let mut control = Peer::connect(&server).await;
    let stream = start_scoped(&mut control).await;
    let (mut observer, _) = observe(&server).await;
    request_transition(&engine, TransitionKind::Suspend);
    entered(&gate).await;
    let active = until(&mut observer, |f| f["capture_transition_active"] == true).await;
    assert_eq!(active["stream_id"], stream);
    control
        .send("stop", json!({"attempt_id": stream,"cause":"operator"}))
        .await;
    until(&mut observer, |f| f["stop_cause"] == "operator").await;
    gate.release.send(()).unwrap();
    assert_eq!(control.next().await["result"]["outcome"], "released");
    let vacant = until(&mut observer, |f| f["vacant"] == true).await;
    assert_eq!(vacant["capture_transition_active"], false);
    assert_end(&vacant, &stream, "released", "operator");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cut_in_undoes_an_applied_preview_only_on_the_registered_stream() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let stream = start_legacy(&server, &mut apply).await;
    let preview = engine.preview_leg.capture_geometry();
    let previous = preview.current();
    let applied = apply
        .call(
            "change-config",
            json!({"stream_id":stream,"attempt_id":"reused","resolution":"1280x720"}),
        )
        .await;
    assert_eq!(applied["result"]["phase"], "applied", "{applied}");
    let candidate = preview.current();
    let undo = json!({"attempt_id":stream,"cause":"operator","discard_change":"reused"});
    let first = stop.call("stop", undo.clone()).await;
    let restored = preview.current();
    let duplicate = stop.call("stop", undo.clone()).await;
    let replacement = start_legacy(&server, &mut apply).await;
    let next = apply
        .call(
            "change-config",
            json!({"stream_id":replacement,"attempt_id":"reused","resolution":"1920x1080"}),
        )
        .await;
    let next_geometry = preview.current();
    let delayed = stop.call("stop", undo).await;
    let final_geometry = preview.current();
    let after_delay = view(&server).await;
    stop.call("stop", Value::Null).await;

    assert_eq!(
        restored, previous,
        "the overtaken geometry became the idle preview"
    );
    assert_ne!(
        candidate, previous,
        "Apply did not record its tentative geometry"
    );
    assert_eq!(applied["result"]["attempt_id"], "reused", "{applied}");
    assert_eq!(first["result"]["outcome"], "released", "{first}");
    assert_eq!(duplicate["result"]["outcome"], "not_target", "{duplicate}");
    assert_eq!(next["result"]["phase"], "applied", "{next}");
    assert_ne!(next_geometry, candidate);
    assert_eq!(delayed["result"]["outcome"], "not_target", "{delayed}");
    assert_eq!(final_geometry, next_geometry);
    assert_view(&after_delay, "streaming", Some(&replacement), false);
}
