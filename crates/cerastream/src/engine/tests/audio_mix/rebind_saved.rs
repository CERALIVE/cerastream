//! A saved binding is the one the last answer gave, and a picture keeps its own sound
//! through a config change, its rollback and every graph they build.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::messages::{ChangeConfigParams, ConfigChangePhase, StartParams, StreamState};
use parking_lot::Mutex;

use super::super::super::config_change::TestChangeIo;
use super::super::harness::*;
use super::super::Engine;
use super::live_harness::Live;
use super::rebind::source_and_mic;
use super::rebind_guards::{poll_once, reached, refused_unheard, subscribe};
use super::rebind_transaction::switch_source;

const STEPS: [&str; 6] = [
    "admitted", "opened", "swapped", "draining", "drained", "closing",
];

also_on_pipewire!(
    audio_mix_config_change_at_every_step_never_saves_an_unanswered_rebind,
    audio_mix_rollback_at_every_step_never_saves_an_unanswered_rebind,
    audio_mix_rollback_puts_the_sound_back_with_the_picture,
    audio_mix_rollback_under_another_mic_authorization_restores_the_proven_sound,
    audio_mix_rollback_keeps_the_operators_levels_as_intent,
    audio_mix_switch_made_while_a_change_waits_reaches_its_graph,
    audio_mix_switch_made_while_a_candidate_proves_itself_outlives_it,
    audio_mix_switch_made_while_a_rollback_proves_itself_outlives_it,
    audio_mix_rollback_during_camera_recovery_keeps_the_backups_sound,
);

type Opened = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

fn source_device(start: &StartParams) -> Option<String> {
    let inputs = start.audio.as_ref()?.inputs.as_ref()?;
    inputs[0].device.clone()
}

fn pair(picture: &str, sound: &str) -> (Option<String>, Option<String>) {
    (Some(picture.into()), Some(sound.into()))
}

/// Picture A and its sound, started and proven good.
fn proven() -> Live {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 500), 440.0) > -30.0);
    let start = {
        let mut inner = live.h.engine.inner.lock();
        let mut start = inner.current_params.clone().unwrap();
        start.input_id = Some("video-A".into());
        inner.current_params = Some(start.clone());
        inner.intent.on_operator_start(start.clone());
        start
    };
    live.h.engine.force_known_good(start);
    live
}

/// The real transaction, with `committed` in place of each graph it starts: the pair that
/// graph was built for, then the engine it runs on. The first `refused` fail their gate.
fn changes(
    live: &Live,
    refused: usize,
    committed: impl Fn(&Engine, usize) + Send + Sync + 'static,
) -> Opened {
    let opened = Opened::default();
    let (seen, calls) = (Arc::clone(&opened), AtomicUsize::new(0));
    *live.h.engine.test_change_io.lock() = Some(Arc::new(TestChangeIo::starting(Box::new(
        move |engine, params| {
            seen.lock()
                .push((params.input_id.clone(), source_device(params)));
            {
                let mut inner = engine.inner.lock();
                inner.current_params = Some(params.clone());
                inner.state = StreamState::Streaming;
                inner.session = Some(super::super::super::Session::fake(Arc::new(NullTransport)));
            }
            let call = calls.fetch_add(1, Ordering::SeqCst);
            committed(engine, call);
            if call < refused {
                return Err("the new graph never gated".into());
            }
            Ok(())
        },
    ))));
    opened
}

fn resize() -> ChangeConfigParams {
    ChangeConfigParams {
        resolution: Some("1280x720".into()),
        ..Default::default()
    }
}

fn intended(live: &Live) -> (Option<String>, Option<String>) {
    let inner = live.h.engine.inner.lock();
    let intended = inner.intent.intended.as_ref().unwrap();
    (intended.input_id.clone(), source_device(intended))
}

/// The live switch of a picture and, as another client does it, of its sound.
fn switch(engine: &Engine, leg_device: &str, picture: &str) {
    std::thread::scope(|scope| {
        let client = scope.spawn(|| switch_source(engine, leg_device));
        client.join().unwrap().unwrap();
    });
    engine.inner.lock().intent.on_switch_input(picture);
}

#[tokio::test]
async fn audio_mix_config_change_at_every_step_never_saves_an_unanswered_rebind() {
    for step in STEPS {
        let live = proven();
        let mut events = subscribe(&live);
        let opened = changes(&live, 0, |_, _| ());
        let (at_step, release) = live.h.mix.hold_at(step);
        let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        reached(at_step).await;
        let change = live.h.engine.change_config(resize()).await.unwrap();
        assert_eq!(change.phase, ConfigChangePhase::Applied, "{step}");
        assert_eq!(live.h.capturing(), Vec::<String>::new(), "{step}");
        drop(release);
        refused_unheard(request.await, &mut events);
        assert_eq!(*opened.lock(), [pair("video-A", "hw:CARD=A")], "{step}");
        assert_eq!(intended(&live), pair("video-A", "hw:CARD=A"), "{step}");
    }
}

#[tokio::test]
async fn audio_mix_rollback_at_every_step_never_saves_an_unanswered_rebind() {
    for step in STEPS {
        let live = proven();
        let mut events = subscribe(&live);
        let opened = changes(&live, 1, |_, _| ());
        let (at_step, release) = live.h.mix.hold_at(step);
        let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        reached(at_step).await;
        let change = live.h.engine.change_config(resize()).await.unwrap();
        assert_eq!(change.phase, ConfigChangePhase::Reverted, "{step}");
        drop(release);
        refused_unheard(request.await, &mut events);
        let a = pair("video-A", "hw:CARD=A");
        assert_eq!(*opened.lock(), [a.clone(), a.clone()], "{step}");
        assert_eq!(intended(&live), a, "{step}");
    }
}

#[tokio::test]
async fn audio_mix_rollback_puts_the_sound_back_with_the_picture() {
    let live = proven();
    let opened = changes(&live, 1, |_, _| ());
    live.h.engine.inner.lock().intent.on_switch_input("video-C");
    live.rebind("source", "hw:CARD=C").await.unwrap();
    assert_eq!(intended(&live), pair("video-C", "hw:CARD=C"));
    let first = live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(first.phase, ConfigChangePhase::Reverted);
    assert_eq!(intended(&live), pair("video-C", "hw:CARD=C"));
    let second = live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(second.phase, ConfigChangePhase::Applied);
    // The rollback rebuilds the proven graph on A and puts the switched C back on air,
    // with the sound C had live.
    assert_eq!(
        *opened.lock(),
        [
            pair("video-C", "hw:CARD=C"),
            pair("video-A", "hw:CARD=C"),
            pair("video-C", "hw:CARD=C"),
        ]
    );
}

/// The switched C stays the pick the rollback puts on air, but its live sound comes
/// with it only under the microphone authorization the proven graph ran with. Once the
/// stream requires proof the proven graph never had, the proven sound comes back.
#[tokio::test]
async fn audio_mix_rollback_under_another_mic_authorization_restores_the_proven_sound() {
    let live = proven();
    let opened = changes(&live, 1, |_, _| ());
    live.h.engine.inner.lock().intent.on_switch_input("video-C");
    live.rebind("source", "hw:CARD=C").await.unwrap();
    let required = super::super::super::mic_routes::BoundAudio::no_local();
    live.h.engine.inner.lock().intent.bound_audio = Some(Arc::new(required));
    let result = live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    assert_eq!(
        *opened.lock(),
        [pair("video-C", "hw:CARD=C"), pair("video-A", "hw:CARD=A")]
    );
    assert_eq!(intended(&live), pair("video-C", "hw:CARD=A"));
    assert_eq!(live.h.engine.inner.lock().state, StreamState::Streaming);
}

/// The operator's gain, mute and delay are intent, and stay it.
#[tokio::test]
async fn audio_mix_rollback_keeps_the_operators_levels_as_intent() {
    let live = proven();
    changes(&live, 1, |_, _| ());
    live.update(serde_json::json!([
        {"input_id": "source", "gain_db": -6.0, "mute": true, "delay_ms": 120}
    ]))
    .await;
    live.rebind("source", "silence").await.unwrap();
    let result = live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    let restored = live.h.engine.inner.lock().current_params.clone().unwrap();
    let restored = restored.audio.unwrap().inputs.unwrap().remove(0);
    assert_eq!(
        (restored.gain_db, restored.mute, restored.delay_ms),
        (Some(-6.0), Some(true), Some(120))
    );
    assert_eq!(
        (restored.device.as_deref(), restored.silent),
        (Some("hw:CARD=A"), None)
    );
    let kept = live.h.engine.inner.lock().intent.intended.clone().unwrap();
    let source = kept.audio.unwrap().inputs.unwrap().remove(0);
    assert_eq!((source.gain_db, source.mute), (Some(-6.0), Some(true)));
    assert_eq!(
        (source.device.as_deref(), source.silent),
        (Some("hw:CARD=A"), None)
    );
}

#[tokio::test]
async fn audio_mix_switch_made_while_a_change_waits_reaches_its_graph() {
    let live = proven();
    let opened = changes(&live, 0, |_, _| ());
    let lifecycle = live.h.engine.lifecycle.lock().await;
    let mut change = Box::pin(live.h.engine.change_config(resize()));
    assert!(!poll_once(change.as_mut()), "the change waits its turn");
    switch(&live.h.engine, "hw:CARD=C", "video-C");
    drop(lifecycle);
    assert_eq!(change.await.unwrap().phase, ConfigChangePhase::Applied);
    assert_eq!(*opened.lock(), [pair("video-C", "hw:CARD=C")]);
    assert_eq!(intended(&live), pair("video-C", "hw:CARD=C"));
}

/// A session that runs `next`, switched to picture and sound C before it has proven itself.
fn switched_candidate(next: &Harness, at: usize) -> impl Fn(&Engine, usize) + Send + Sync {
    let session = Mutex::new(Some(next.session()));
    move |engine, call| {
        if call == at {
            engine.inner.lock().session = session.lock().take();
            switch(engine, "hw:CARD=C", "video-C");
        }
    }
}

#[tokio::test]
async fn audio_mix_switch_made_while_a_candidate_proves_itself_outlives_it() {
    let live = proven();
    let next = Harness::new(source_and_mic("hw:CARD=A"));
    next.play();
    assert!(goertzel(&next.window(1, 200, 500), 440.0) > -30.0);
    let opened = changes(&live, 0, switched_candidate(&next, 0));
    live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(intended(&live), pair("video-C", "hw:CARD=C"));
    live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(
        *opened.lock(),
        [pair("video-A", "hw:CARD=A"), pair("video-C", "hw:CARD=C")]
    );
}

#[tokio::test]
async fn audio_mix_switch_made_while_a_rollback_proves_itself_outlives_it() {
    let live = proven();
    let next = Harness::new(source_and_mic("hw:CARD=A"));
    next.play();
    assert!(goertzel(&next.window(1, 200, 500), 440.0) > -30.0);
    let opened = changes(&live, 1, switched_candidate(&next, 1));
    let change = live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(change.phase, ConfigChangePhase::Reverted);
    assert_eq!(intended(&live), pair("video-C", "hw:CARD=C"));
    live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(
        *opened.lock(),
        [
            pair("video-A", "hw:CARD=A"),
            pair("video-A", "hw:CARD=A"),
            pair("video-C", "hw:CARD=C"),
        ]
    );
}

/// During camera recovery the stream runs adapted on the backup C while the pick stays
/// A. A change that fails there rolls back onto C, and C keeps the sound it had before
/// the change: a sound re-bound while the failed candidate proved itself went with that
/// candidate, not with the backup's picture.
#[tokio::test]
async fn audio_mix_rollback_during_camera_recovery_keeps_the_backups_sound() {
    use cerastream_ipc::events::{SuspensionKind, TransitionKind};
    let live = proven();
    {
        let mut inner = live.h.engine.inner.lock();
        inner.current_params.as_mut().unwrap().input_id = Some("video-C".into());
        inner.intent.suspension = Some(super::super::super::intent::Suspension {
            kind: TransitionKind::Adapt,
            suspension_kind: SuspensionKind::RateAdapted,
            since_ms: 0,
        });
        let ctx = super::super::super::capture_rebind::CaptureRebindCtx::fake_degraded_selected(
            "video-A",
        );
        inner.session.as_mut().unwrap().rebind = Some(ctx);
    }
    let next = Harness::new(source_and_mic("hw:CARD=A"));
    next.play();
    assert!(goertzel(&next.window(1, 200, 500), 440.0) > -30.0);
    let candidate = Mutex::new(Some(next.session()));
    let opened = changes(&live, 1, move |engine, call| {
        if call == 0 {
            engine.inner.lock().session = candidate.lock().take();
            std::thread::scope(|scope| {
                let client = scope.spawn(|| switch_source(engine, "hw:CARD=C"));
                client.join().unwrap().unwrap();
            });
        }
    });
    let result = live.h.engine.change_config(resize()).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Reverted);
    assert_eq!(
        *opened.lock(),
        [pair("video-C", "hw:CARD=A"), pair("video-C", "hw:CARD=A")]
    );
    assert_eq!(intended(&live), pair("video-A", "hw:CARD=A"));
    assert_eq!(live.h.engine.inner.lock().state, StreamState::Streaming);
}
