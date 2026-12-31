//! Force blocked state changes and a late first unlock_stop during preflight.

use super::*;
use gst::glib;
use gstreamer_base::prelude::BaseSrcExt;
use gstreamer_base::subclass::{base_src::CreateSuccess, prelude::*};
use parking_lot::{Condvar, Mutex};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Instant;

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct State {
    playing: bool,
    clearing: bool,
    stops: usize,
    flushing: bool,
    reading: bool,
    rescue: bool,
}

#[derive(Default)]
pub struct LateClear {
    state: Mutex<State>,
    changed: Condvar,
    alsa_gate: Mutex<Option<TransitionGate>>,
}

struct TransitionGate {
    step: gst::StateChange,
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

impl LateClear {
    fn wait(&self, ready: impl Fn(&State) -> bool) -> bool {
        let mut state = self.state.lock();
        !self
            .changed
            .wait_while_for(&mut state, |s| !ready(s), LIMIT)
            .timed_out()
    }
}

#[glib::object_subclass]
impl ObjectSubclass for LateClear {
    const NAME: &'static str = "CerastreamLateClearSource";
    type Type = Source;
    type ParentType = gstreamer_base::BaseSrc;
}

impl ObjectImpl for LateClear {}
impl GstObjectImpl for LateClear {}
impl ElementImpl for LateClear {
    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PADS: OnceLock<Vec<gst::PadTemplate>> = OnceLock::new();
        PADS.get_or_init(|| {
            vec![gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &DEFAULT_AUDIO_CAPS.parse().unwrap(),
            )
            .unwrap()]
        })
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        let gate = self.alsa_gate.lock();
        if let Some(gate) = gate.as_ref() {
            if transition == gate.step {
                gate.entered.send(()).map_err(|_| gst::StateChangeError)?;
                gate.resume
                    .recv_timeout(LIMIT)
                    .map_err(|_| gst::StateChangeError)?;
            }
            return self.parent_change_state(transition);
        }
        drop(gate);
        let starting = transition == gst::StateChange::PausedToPlaying;
        if starting {
            self.state.lock().playing = true;
        }
        let result = self.parent_change_state(transition)?;
        // Do not let the caller close before the task picks up the clear.
        if starting && !self.wait(|s| s.clearing) {
            return Err(gst::StateChangeError);
        }
        Ok(result)
    }
}

impl BaseSrcImpl for LateClear {
    fn unlock(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = self.state.lock();
        if state.clearing {
            state.stops += 1;
        }
        state.flushing = true;
        self.changed.notify_all();
        Ok(())
    }

    fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = self.state.lock();
        if state.playing && !state.clearing {
            state.clearing = true;
            self.changed.notify_all();
            drop(state);
            self.wait(|s| s.stops >= 2 || s.rescue);
            state = self.state.lock();
        }
        state.flushing = false;
        Ok(())
    }

    fn create(
        &self,
        _: u64,
        _: Option<&mut gst::BufferRef>,
        _: u32,
    ) -> Result<CreateSuccess, gst::FlowError> {
        let mut state = self.state.lock();
        state.reading = state.stops >= 2 && !state.flushing;
        self.changed.notify_all();
        drop(state);
        self.wait(|s| s.rescue || s.flushing);
        Err(gst::FlowError::Flushing)
    }
}

glib::wrapper! {
    pub struct Source(ObjectSubclass<LateClear>)
        @extends gstreamer_base::BaseSrc, gst::Element, gst::Object;
}

fn blocked_alsa_probe(step: gst::StateChange, stop: bool) {
    use crate::engine::capture_resilience::StartOrigin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    gst::init().unwrap();
    let source: Source = glib::Object::new();
    source.set_live(true);
    // Only the state transition should block, never the synthetic read.
    source.imp().state.lock().rescue = true;
    let (entered, parked) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *source.imp().alsa_gate.lock() = Some(TransitionGate {
        step,
        entered,
        resume,
    });
    let owner = Arc::new(CaptureRelease::default());
    let cancel = Arc::new(cerastream_transport::ReconnectCancel::default());
    let safety = super::super::AudioSafety {
        kept: Some(Arc::clone(&owner)),
        cancel: Some(Arc::clone(&cancel)),
    };
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let input = source.clone();
    let factory: Arc<AudioSourceFactory> = Arc::new(move |_| {
        count.fetch_add(1, Ordering::Relaxed);
        Ok(input.clone().upcast())
    });
    let probe = |safety: &super::super::AudioSafety| {
        probe_with_safety(
            AudioBackend::Alsa,
            "held",
            Duration::from_secs(1),
            Arc::clone(&factory),
            safety,
        )
    };
    let (tx, rx) = mpsc::channel();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| tx.send(probe(&safety)).unwrap());
        parked.recv_timeout(LIMIT).unwrap();
        if stop {
            cancel.cancel();
        }
        let result = rx.recv_timeout(Duration::from_secs(2));
        let next = super::super::AudioSafety {
            kept: Some(Arc::clone(&owner)),
            cancel: None,
        };
        assert!(!owner.can_open());
        assert!(next.allows_silence(StartOrigin::Internal));
        assert!(!next.allows_silence(StartOrigin::Operator));
        assert!(matches!(probe(&next), Err(EngineError::ParamsInvalid(_))));
        release.send(()).unwrap();
        result
    });
    assert!(owner.release_all());
    assert!(owner.can_open());
    assert_eq!(source.current_state(), gst::State::Null);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    if stop {
        assert!(matches!(result, Ok(Err(EngineError::StartCancelled))));
    } else {
        assert!(matches!(result, Ok(Err(EngineError::ParamsInvalid(reason)))
            if reason.starts_with("audio-device-unavailable: ALSA")));
    }
}

#[test]
fn a_held_microphone_only_refuses_its_own_endpoint() {
    gst::init().unwrap();
    for backend in [AudioBackend::Alsa, AudioBackend::Pipewire] {
        let owner = Arc::new(CaptureRelease::default());
        let safety = super::super::AudioSafety {
            kept: Some(owner.clone()),
            cancel: None,
        };
        let source: Source = glib::Object::new();
        source.set_live(true);
        source.imp().state.lock().rescue = true;
        let (entered, parked) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *source.imp().alsa_gate.lock() = Some(TransitionGate {
            step: gst::StateChange::ReadyToNull,
            entered,
            resume,
        });
        let held = source.clone();
        let probe = |target, factory| {
            probe_with_safety(
                backend,
                target,
                Duration::from_millis(500),
                factory,
                &safety,
            )
        };
        let open: Arc<AudioSourceFactory> = Arc::new(move |_| Ok(held.clone().upcast()));
        assert!(probe("A", open).is_err());
        parked.recv_timeout(LIMIT).unwrap();
        assert!(probe("A", Arc::new(|_| panic!("reopened a held microphone"))).is_err());
        let working: Arc<AudioSourceFactory> = Arc::new(|_| {
            Ok(gst::ElementFactory::make("audiotestsrc")
                .property("is-live", true)
                .build()
                .unwrap())
        });
        let other = probe("B", working.clone());
        release.send(()).unwrap();
        owner.workers_finished();
        owner.retry_unconfirmed();
        other.expect("the other microphone must open before A closes");
        assert_eq!(source.current_state(), gst::State::Null);
        probe("A", working).expect("the closed microphone is usable again");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_microphone_still_closing_does_not_pin_the_audio_thread_at_stop() {
    use crate::engine::audio_mix_tests::harness::NullTransport;
    use crate::engine::start_attempt::LegacyStream;
    use crate::engine::{Config, Engine, HardwareKind, Session, StreamState};
    use cerastream_ipc::engine::EngineControl;

    gst::init().unwrap();
    for backend in [AudioBackend::Alsa, AudioBackend::Pipewire] {
        let engine = Engine::new(Config::default(), HardwareKind::Generic);
        let safety = super::super::AudioSafety {
            kept: Some(engine.kept_capture.clone()),
            cancel: None,
        };
        let device = super::super::ResolvedAudioDevice::new(backend, "hw:CARD=A", "A")
            .with_safety(safety.clone());
        let source: Source = glib::Object::new();
        source.set_state(gst::State::Ready).unwrap();
        let (entered, parked) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *source.imp().alsa_gate.lock() = Some(TransitionGate {
            step: gst::StateChange::ReadyToNull,
            entered,
            resume,
        });
        let mut session = Session::fake(Arc::new(NullTransport));
        let dropped = source.clone();
        session.audio_thread = Some(std::thread::spawn(move || {
            assert!(super::super::close_capture(&dropped, &device).is_err());
        }));
        {
            let mut inner = engine.inner.lock();
            let mut legacy = LegacyStream::new().unwrap();
            legacy.mark_committed();
            inner.legacy_stream = Some(legacy);
            inner.state = StreamState::Streaming;
            inner.session = Some(session);
        }
        parked.recv_timeout(LIMIT).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(2), engine.stop(None)).await;
        let held = !safety.available(backend, "hw:CARD=A", "A");
        let peer = safety.available(backend, "hw:CARD=B", "B");
        release.send(()).unwrap();
        answer.expect("the native close held Stop").unwrap();
        assert!(held && peer);
        engine.kept_capture.workers_finished();
        engine.capture_rebind_tick();
        assert_eq!(source.current_state(), gst::State::Null);
        assert!(safety.available(backend, "hw:CARD=A", "A"));
    }
}

#[test]
fn blocked_alsa_playing_refuses_reopen_until_null() {
    blocked_alsa_probe(gst::StateChange::PausedToPlaying, false);
}

#[test]
fn blocked_alsa_close_refuses_success_and_retry() {
    blocked_alsa_probe(gst::StateChange::ReadyToNull, false);
}

#[test]
fn stop_during_alsa_close_preserves_the_release_fence() {
    blocked_alsa_probe(gst::StateChange::ReadyToNull, true);
}

#[test]
fn lost_stop_returns_refusal_and_keeps_capture_until_null() {
    gst::init().unwrap();
    let source: Source = glib::Object::new();
    source.set_live(true);
    let owner = Arc::new(CaptureRelease::default());
    let safety = super::super::AudioSafety {
        kept: Some(owner.clone()),
        cancel: None,
    };
    let input = source.clone();
    let (tx, rx) = mpsc::channel();
    let caller = std::thread::spawn(move || {
        let result = probe_with_safety(
            AudioBackend::Pipewire,
            "late",
            Duration::from_secs(1),
            Arc::new(move |_| Ok(input.clone().upcast())),
            &safety,
        );
        tx.send(result).unwrap();
    });

    let lost = source.imp().wait(|s| s.reading);
    let result = rx.recv_timeout(Duration::from_secs(2));
    let fenced = !owner.can_open();
    source.imp().state.lock().rescue = true;
    source.imp().changed.notify_all();
    caller.join().unwrap();
    assert!(owner.release_all());
    assert!(owner.can_open());
    assert_eq!(source.current_state(), gst::State::Null);
    assert!(lost, "did not reach read after both stop requests");
    assert!(
        matches!(result, Ok(Err(EngineError::ParamsInvalid(_)))),
        "probe did not refuse while close was blocked: {result:?}"
    );
    assert!(fenced, "capture was reusable before NULL");
}

#[test]
fn delivered_audio_does_not_excuse_an_unconfirmed_close() {
    gst::init().unwrap();
    let pipeline = build_audio_probe_pipeline(AudioBackend::Pipewire, "live", &|_| {
        let source = make("audiotestsrc")?;
        source.set_property("is-live", true);
        Ok(source)
    })
    .unwrap();
    let sink = pipeline.iterate_sinks().next().unwrap().unwrap();
    let delivered = super::super::watch_audio_delivery(&sink).unwrap();
    let bus = pipeline.bus().unwrap();
    let (release, held) = mpsc::channel();
    let gate = Mutex::new(Some(held));
    let (entered, parked) = mpsc::channel();
    bus.set_sync_handler(move |_, msg| {
        if matches!(msg.view(), gst::MessageView::StateChanged(s)
            if s.old() == gst::State::Paused && s.current() == gst::State::Ready)
        {
            let held = gate.lock().take();
            if let Some(held) = held {
                let _ = entered.send(());
                let _ = held.recv_timeout(LIMIT);
            }
        }
        gst::BusSyncReply::Pass
    });
    let owner = CaptureRelease::default();
    let (tx, rx) = mpsc::channel();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let ready = probe_pipewire(
                &pipeline,
                Instant::now() + LIMIT,
                &owner,
                &super::super::AudioSafety::default(),
            );
            tx.send(ready).unwrap();
        });
        parked.recv_timeout(LIMIT).unwrap();
        let result = rx.recv_timeout(Duration::from_secs(2));
        release.send(()).unwrap();
        result
    });
    assert!(owner.release_all());
    bus.unset_sync_handler();
    assert_ne!(delivered.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(matches!(result, Ok(Ok(false))), "{result:?}");
}

#[test]
fn playing_without_audio_passes_after_clean_close_on_both_backends() {
    gst::init().unwrap();
    for backend in [AudioBackend::Alsa, AudioBackend::Pipewire] {
        let start = Instant::now();
        let result = probe_audio_open_with_factory(
            backend,
            "quiet",
            Duration::from_millis(100),
            Arc::new(|_| {
                Ok(gstreamer_app::AppSrc::builder()
                    .is_live(true)
                    .build()
                    .upcast())
            }),
        );
        result.unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < LIMIT);
        if backend == AudioBackend::Pipewire {
            assert!(
                elapsed >= Duration::from_millis(100),
                "closed before the grace period"
            );
        }
    }
}

fn open_after_quiet_probe(remaining: Duration, bridge_delivers: bool) -> Result<(), EngineError> {
    use super::super::{
        build_pipewire_capture_bridge, fix_clock, pipewire_program_source, ResolvedAudioDevice,
    };

    gst::init().unwrap();
    let backend = AudioBackend::Pipewire;
    let target = "slow";
    let probe = gstreamer_app::AppSrc::builder().is_live(true).build();
    let first = probe.clone();
    // Card recovery has left only a short grace period. No PCM is available
    // on this open. The independent program open must still get its chance.
    probe_audio_open_with_factory(
        backend,
        target,
        remaining,
        Arc::new(move |_| Ok(first.clone().upcast())),
    )
    .expect("a PLAYING probe closed at NULL must not veto the program open");
    assert_eq!(probe.current_state(), gst::State::Null);
    let program = gst::Pipeline::new();
    fix_clock(&program);
    let input = pipewire_program_source(&program, "receiver")?;
    let device = ResolvedAudioDevice::new(backend, target, target);
    let factory: Arc<AudioSourceFactory> = Arc::new(move |_| {
        let source = make(if bridge_delivers {
            "audiotestsrc"
        } else {
            "appsrc"
        })?;
        source.set_property("is-live", true);
        Ok(source)
    });
    let _bridge = build_pipewire_capture_bridge(
        &device,
        &program_audio_source_spec(backend, target),
        factory,
        &input,
        &Arc::default(),
    )?;
    Ok(())
}

#[test]
fn slow_microphone_can_deliver_on_the_program_open() {
    open_after_quiet_probe(Duration::from_millis(100), true).unwrap();
}

#[test]
fn earlier_mix_input_can_use_up_the_wait_but_not_veto_an_immediate_open() {
    open_after_quiet_probe(Duration::ZERO, true).unwrap();
}

#[test]
fn still_quiet_microphone_is_refused_by_the_program_bridge() {
    let error = open_after_quiet_probe(Duration::from_millis(100), false).unwrap_err();
    assert_eq!(
        error.to_string(),
        audio_device_unavailable(AudioBackend::Pipewire, "slow").to_string()
    );
}
