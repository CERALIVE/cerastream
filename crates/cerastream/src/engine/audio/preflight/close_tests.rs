//! Force the live source's first unlock_stop to race both shutdown unlocks.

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
