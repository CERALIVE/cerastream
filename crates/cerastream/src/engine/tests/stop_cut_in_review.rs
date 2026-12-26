use std::sync::atomic::AtomicBool;

use gst::glib;
use gst::subclass::prelude::*;
use gstreamer as gst;

use super::*;

const BOUND: Duration = Duration::from_secs(5);
type Hold = (oneshot::Sender<()>, mpsc::Receiver<()>);

mod native {
    use super::*;

    #[derive(Default)]
    pub struct Capture {
        pub(super) hold: parking_lot::Mutex<Option<Hold>>,
        pub(super) refuse: AtomicBool,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Capture {
        const NAME: &'static str = "CerastreamStopCutInReviewCapture";
        type Type = super::Capture;
        type ParentType = gst::Element;
    }
    impl ObjectImpl for Capture {}
    impl GstObjectImpl for Capture {}
    impl ElementImpl for Capture {
        fn change_state(
            &self,
            step: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if step == gst::StateChange::ReadyToNull {
                let hold = self.hold.lock().take();
                if let Some((entered, resume)) = hold {
                    entered.send(()).unwrap();
                    let _ = resume.recv_timeout(BOUND);
                }
                if self.refuse.load(Ordering::Acquire) {
                    return Err(gst::StateChangeError);
                }
            }
            self.parent_change_state(step)
        }
    }
}

glib::wrapper! {
    pub struct Capture(ObjectSubclass<native::Capture>)
        @extends gst::Element, gst::Object;
}

impl Capture {
    fn hold_close(&self, refuse: bool) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (entered, ready) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        *self.imp().hold.lock() = Some((entered, wait));
        self.imp().refuse.store(refuse, Ordering::Release);
        (ready, release)
    }
}

fn session_capture(engine: &Engine, capture: &Capture) {
    let pipeline = engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .clone();
    pipeline.add(capture).unwrap();
    capture.set_state(gst::State::Ready).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn review_cut_in_legacy_stop_waits_for_terminal_release() {
    legacy_terminal(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn review_cut_in_legacy_stop_does_not_acknowledge_null_refusal() {
    legacy_terminal(true).await;
}

async fn legacy_terminal(refuse: bool) {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut control = Peer::connect(&server).await;
    let stream = start_legacy(&server, &mut control).await;
    let (mut observer, _) = observe(&server).await;
    let capture: Capture = glib::Object::new();
    session_capture(&engine, &capture);
    let (entered, resume) = capture.hold_close(refuse);
    engine.set_change_deadlines(ChangeDeadlines {
        teardown_ms: 200,
        ..ChangeDeadlines::PRODUCTION
    });
    control.send("stop", Value::Null).await;
    timeout(BOUND, entered).await.unwrap().unwrap();
    let first = control.next().await;
    let retry = control.call("stop", Value::Null).await;
    let retained = view(&server).await;
    resume.send(()).unwrap();
    let end = until_reaping(&engine, &mut observer, |f| f["last_end"].is_object()).await;
    assert_eq!(
        first["error"]["data"]["code"], "cerastream.state.stop_retiring",
        "{first}"
    );
    assert_eq!(
        retry["error"]["data"]["code"], "cerastream.state.stop_retiring",
        "{retry}"
    );
    assert_eq!(retained["vacant"], false, "{retained}");
    if refuse {
        assert_end(&end, &stream, "quarantined", "client");
        let again = control.call("stop", Value::Null).await;
        assert!(
            again["result"].is_null(),
            "NULL refusal acknowledged: {again}"
        );
        capture.imp().refuse.store(false, Ordering::Release);
        capture.set_state(gst::State::Null).unwrap();
    } else {
        assert_end(&end, &stream, "released", "client");
        assert_eq!(end["vacant"], true);
        assert_eq!(
            control.call("stop", Value::Null).await["result"]["state"],
            "idle"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn review_cut_in_operator_is_not_masked_by_the_first_client_cause() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut apply = Peer::connect(&server).await;
    let mut old = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let (mut observer, _) = observe(&server).await;
    let capture: Capture = glib::Object::new();
    session_capture(&engine, &capture);
    let (entered, resume) = capture.hold_close(false);
    let launches = Arc::new(AtomicUsize::new(0));
    engine.set_test_session_factory(Arc::new({
        let launches = launches.clone();
        move || {
            launches.fetch_add(1, Ordering::Relaxed);
            Err(EngineError::Internal("must not relaunch after Stop".into()))
        }
    }));
    apply
        .send(
            "change-config",
            json!({"stream_id":stream,"resolution":"1280x720"}),
        )
        .await;
    timeout(BOUND, entered).await.unwrap().unwrap();
    old.send("stop", Value::Null).await;
    until(&mut observer, |f| f["stop_cause"] == "client").await;
    let stop = engine.stop_impl(Some(
        serde_json::from_value(json!({"attempt_id":stream,"cause":"operator"})).unwrap(),
    ));
    tokio::pin!(stop);
    tokio::select! {
        biased;
        reply = &mut stop => panic!("operator Stop returned before release: {reply:?}"),
        () = std::future::ready(()) => {}
    }
    resume.send(()).unwrap();
    let result = apply.next().await;
    let _ = old.next().await;
    let _ = stop.await.unwrap();
    assert_eq!(launches.load(Ordering::Relaxed), 0, "{result}");
    assert_eq!(result["result"]["reason"], "stopped", "{result}");
    assert_end(&view(&server).await, &stream, "released", "client");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn review_cut_in_first_apply_does_not_roll_back_to_an_ended_stream() {
    let (engine, server, _gate) = gated_setup(0, &[4]);
    let mut peer = Peer::connect(&server).await;
    let a = start_scoped(&mut peer).await;
    let reply = peer
        .call(
            "change-config",
            json!({"stream_id":a,
        "attempt_id":"discarded-a", "resolution":"1280x720"}),
        )
        .await;
    assert_eq!(reply["result"]["phase"], "applied", "{reply}");
    let stopped = peer
        .call(
            "stop",
            json!({"attempt_id":a,"cause":"operator",
        "discard_change":"discarded-a"}),
        )
        .await;
    assert_eq!(stopped["result"]["outcome"], "released");
    let id = peer.prepare().await;
    let mut params = start_with(&id);
    params["srt"]["port"] = json!(9123);
    let started = peer.call("start", params).await;
    assert_eq!(started["result"]["attempt_id"], id, "{started}");
    // The new stream has only one picture. Neither it nor the ended
    // stream's proven settings may authorize a rollback.
    engine.inner.lock().session.as_mut().unwrap().picture =
        crate::engine::launch_watch::Picture::fixture_with_frames(Arc::new(AtomicU64::new(1)));
    let reply = peer
        .call("change-config", json!({"stream_id":id,"framerate":30}))
        .await;
    assert_eq!(reply["result"]["phase"], "rollback_failed", "{reply}");
    assert!(
        reply["result"]["reason"]
            .as_str()
            .unwrap()
            .ends_with("no_known_good"),
        "{reply}"
    );
}

struct HeldMonitor {
    hold: parking_lot::Mutex<Option<Hold>>,
    expired: Arc<AtomicBool>,
}

impl crate::engine::audio_backend::AudioMonitorHandle for HeldMonitor {
    fn initial_enumeration_settled(&self) -> bool {
        true
    }
    fn stop(&mut self) {}
    fn wait_initial_enumeration(&self, _: Duration) -> bool {
        let hold = self.hold.lock().take();
        if let Some((entered, wait)) = hold {
            entered.send(()).unwrap();
            self.expired
                .store(wait.recv_timeout(BOUND).is_err(), Ordering::Release);
        }
        true
    }
}

struct MonitorFactory(parking_lot::Mutex<Option<HeldMonitor>>);

impl crate::engine::audio_backend::AudioMonitorFactory for MonitorFactory {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<cerastream_core::sources::DeviceRegistry>>,
        _: cerastream_core::config::AudioBackend,
    ) -> Result<Box<dyn crate::engine::audio_backend::AudioMonitorHandle>, String> {
        Ok(Box::new(self.0.lock().take().unwrap_or(HeldMonitor {
            hold: parking_lot::Mutex::new(None),
            expired: Arc::default(),
        })))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn review_cut_in_backend_listing_does_not_block_stop_match() {
    use cerastream_core::config::AudioBackend;

    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut apply = Peer::connect(&server).await;
    let mut stop = Peer::connect(&server).await;
    let stream = start_scoped(&mut apply).await;
    let (mut observer, _) = observe(&server).await;
    let (entered, ready) = oneshot::channel();
    let (resume, wait) = mpsc::channel();
    let expired = Arc::new(AtomicBool::new(false));
    let factory = Arc::new(MonitorFactory(parking_lot::Mutex::new(None)));
    engine.install_test_audio_monitor(factory.clone()).unwrap();
    *factory.0.lock() = Some(HeldMonitor {
        hold: parking_lot::Mutex::new(Some((entered, wait))),
        expired: expired.clone(),
    });
    {
        // A preference saved for the next launch changes the backend of this
        // rebuild, without introducing an audio field into change-config.
        let mut config = engine.cfg.lock();
        config.audio.backend = match config.audio.backend {
            AudioBackend::Alsa => AudioBackend::Pipewire,
            AudioBackend::Pipewire => AudioBackend::Alsa,
        };
    }
    apply
        .send(
            "change-config",
            json!({"stream_id":stream,"resolution":"1280x720"}),
        )
        .await;
    tokio::select! {
        ready = timeout(BOUND, ready) => ready.unwrap().unwrap(),
        reply = apply.next() => panic!("change did not reach device enumeration: {reply}"),
    }
    stop.send("stop", json!({"attempt_id":stream,"cause":"operator"}))
        .await;
    let matched = until(&mut observer, |f| f["stop_cause"] == "operator").await;
    let listing_was_held = resume.send(()).is_ok() && !expired.load(Ordering::Acquire);
    let changed = apply.next().await;
    let _ = stop.next().await;
    assert!(
        listing_was_held,
        "Stop matched only after enumeration returned"
    );
    assert_eq!(matched["vacant"], false);
    assert_eq!(changed["result"]["reason"], "stopped", "{changed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn review_cut_in_native_probe_refusal_fences_stop_and_preview() {
    let (engine, server, _gate) = gated_setup(0, &[]);
    let mut control = Peer::connect(&server).await;
    let stream = start_scoped(&mut control).await;
    let (mut observer, _) = observe(&server).await;
    let capture: Capture = glib::Object::new();
    let (closing, resume_close) = capture.hold_close(true);
    let pipeline = gst::Pipeline::new();
    let source = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("appsink")
        .build()
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    pipeline
        .add_many([&source, sink.upcast_ref(), capture.upcast_ref()])
        .unwrap();
    source.link(&sink).unwrap();
    let (frame, got_frame) = oneshot::channel();
    let (resume_probe, hold) = mpsc::channel();
    let kept = engine.kept_capture.clone();
    let job = kept.hold_job();
    let probe = tokio::task::spawn_blocking(move || {
        let _job = job;
        crate::engine::probe::run_video_probe(&pipeline, Some(&kept), move |p| {
            p.set_state(gst::State::Playing).unwrap();
            assert!(sink.try_pull_sample(gst::ClockTime::SECOND).is_some());
            frame.send(()).unwrap();
            hold.recv_timeout(BOUND).unwrap();
        })
    });
    timeout(BOUND, got_frame).await.unwrap().unwrap();
    let opened = Arc::new(AtomicBool::new(false));
    engine.preview_leg.set_idle_builder(Box::new({
        let opened = opened.clone();
        move |_| {
            opened.store(true, Ordering::Release);
            crate::engine::IdleBuildOutcome::Failed(crate::engine::PreviewSourceFailure::DeviceBusy)
        }
    }));
    engine.preview_leg_control().activate(Some("camera"));
    control
        .send("stop", json!({"attempt_id":stream,"cause":"operator"}))
        .await;
    until(&mut observer, |f| f["stop_cause"] == "operator").await;
    resume_probe.send(()).unwrap();
    timeout(BOUND, closing).await.unwrap().unwrap();
    assert_eq!(view(&server).await["vacant"], false);
    resume_close.send(()).unwrap();
    let result = probe.await.unwrap();
    let end = until_reaping(&engine, &mut observer, |f| f["last_end"].is_object()).await;
    let stopped = control.next().await;
    capture.imp().refuse.store(false, Ordering::Release);
    if let Some(parent) = capture.parent().and_downcast::<gst::Pipeline>() {
        parent.set_state(gst::State::Null).unwrap();
    } else {
        capture.set_state(gst::State::Null).unwrap();
    }
    assert_eq!(stopped["result"]["outcome"], "quarantined", "{stopped}");
    assert_end(&end, &stream, "quarantined", "operator");
    assert_eq!(end["vacant"], false);
    assert!(!opened.load(Ordering::Acquire));
    assert!(result.is_err(), "a probe with unproved NULL passed");
}
