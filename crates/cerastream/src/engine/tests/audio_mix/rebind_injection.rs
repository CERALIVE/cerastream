//! Stop, a disconnect, or another session at every step where a re-bind waits.
use std::sync::mpsc;
use std::time::Duration;

use cerastream_ipc::engine::EngineControl;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::StreamState;
use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::json;

use super::super::{harness::*, params};
use super::live_harness::Live;
use super::rebind::source_and_mic;
use super::rebind_guards::{
    poll_once, reached, refused_unheard, refused_with, stall_encoder, subscribe, Events,
};

/// Got its turn; opened its capture; swapped; about to drain; drained; about to close the previous
/// capture. It commits (saves, announces and answers) after all of them.
const STEPS: [&str; 6] = [
    "admitted", "opened", "swapped", "draining", "drained", "closing",
];

also_on_pipewire!(
    audio_mix_stop_at_every_step_of_a_rebind_refuses_it_unheard,
    audio_mix_stop_while_a_swap_waits_for_an_idle_point_refuses_the_rebind,
    audio_mix_pipeline_never_waits_for_a_capture_that_waits_for_it,
    audio_mix_stop_while_a_refused_capture_closes_leaves_nothing_running,
    audio_mix_queued_device_rebind_opens_nothing_once_stop_retires_the_mix,
    audio_mix_queued_unknown_device_is_refused_as_inactive_after_stop,
    audio_mix_rebind_never_touches_the_session_that_replaced_its_own,
    audio_mix_disconnect_at_every_step_keeps_the_rebind_and_tells_the_others,
    audio_mix_disconnect_from_a_refused_rebind_tells_nobody,
    audio_mix_second_rebind_waits_out_the_first_at_every_step,
    audio_mix_disconnect_while_waiting_its_turn_changes_nothing,
    audio_mix_disconnected_rebind_is_not_announced_after_stop,
    audio_mix_controls_are_refused_once_stop_has_begun,
);

fn playing() -> Live {
    let live = Live::new(source_and_mic("hw:CARD=A"));
    assert!(goertzel(&live.h.window(1, 200, 500), 400.0) > -30.0);
    live
}

fn all_stopped(live: &Live, step: &str) {
    program_stopped(live, step);
    assert_eq!(live.h.capturing(), Vec::<String>::new(), "{step}: captures");
}

fn program_stopped(live: &Live, step: &str) {
    for element in live.h.pipeline.iterate_recurse() {
        let element = element.unwrap();
        assert_eq!(
            element.current_state(),
            gst::State::Null,
            "{step}: {}",
            element.name()
        );
    }
}

fn switches(events: &mut Events) -> usize {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter(|envelope| matches!(envelope.params, Event::Switch { .. }))
        .count()
}

fn saved_source(live: &Live) -> Option<String> {
    let saved = live.h.engine.inner.lock().current_params.clone();
    saved.and_then(|start| start.audio?.inputs?.remove(0).device)
}

#[tokio::test]
async fn audio_mix_stop_at_every_step_of_a_rebind_refuses_it_unheard() {
    for step in STEPS {
        let live = playing();
        let mut events = subscribe(&live);
        let (at_step, release) = live.h.mix.hold_at(step);
        let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        reached(at_step).await;
        live.h.engine.stop(None).await.unwrap();
        all_stopped(&live, step);
        assert!(!poll_once(request.as_mut()), "{step}: still held");
        drop(release);
        refused_unheard(request.await, &mut events);
        all_stopped(&live, step);
        let left = live.h.captures("A") + live.h.captures("C");
        // Stop disposes live-opened C after NULL; at closing, the rebind already
        // took initial A out of the graph. Other ALSA arms still retain initial A at NULL.
        let own = usize::from(!on_pipewire() && step != "closing");
        assert_eq!(left, own, "{step}: the leg's own capture only");
        let opens = usize::from(step != "admitted");
        assert_eq!(live.h.opens("C"), opens, "{step}: opened once Stop began");
    }
}

#[tokio::test]
async fn audio_mix_stop_while_a_swap_waits_for_an_idle_point_refuses_the_rebind() {
    let live = playing();
    let mut events = subscribe(&live);
    let (blocked_tx, blocked) = mpsc::channel();
    // The old capture's push never returns, so the swap finds no idle point.
    live.h
        .pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
            move |_, _| {
                let _ = blocked_tx.send(());
                gst::PadProbeReturn::Ok
            },
        )
        .unwrap();
    blocked
        .recv_timeout(Duration::from_secs(5))
        .expect("the old capture's push is held");
    let (opened, release) = live.h.mix.hold_at("opened");
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    reached(opened).await;
    drop(release);
    live.h.engine.stop(None).await.unwrap();
    refused_unheard(request.await, &mut events);
    all_stopped(&live, "idle wait");
}

/// The refused capture's thread is still inside the leg and only Stop can free it, so none
/// of what Stop does in turn may wait for that capture: the actuator it joins takes each
/// branch, then comes the EOS, then the NULL transition.
#[tokio::test]
async fn audio_mix_pipeline_never_waits_for_a_capture_that_waits_for_it() {
    for moment in ["refused", "closing", "stopping"] {
        let live = playing();
        let (full_tx, full) = mpsc::channel();
        let queue = live.h.pipeline.by_name("a_in_queue_0_1").unwrap();
        queue.connect("overrun", false, move |_| {
            let _ = full_tx.send(());
            None
        });
        let (encoder, stall) = stall_encoder(&live);
        let (drained, let_drained) = live.h.mix.hold_at("drained");
        let (closing, let_closing) = live.h.mix.hold_at("closing");
        let pressure =
            (moment == "refused" && !on_pipewire()).then(|| live.h.mix.hold_at("opened"));
        let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        let full_capture = if let Some((opened, let_opened)) = pressure {
            reached(opened).await;
            let [source]: [gst::Element; 1] = live.h.sources("C").try_into().unwrap();
            let switch = std::iter::successors(source.parent(), GstObjectExt::parent)
                .take_while(|parent| !parent.is::<gst::Pipeline>())
                .filter_map(|parent| parent.downcast::<gst::Bin>().ok())
                .flat_map(|bin| bin.children())
                .find(|element| {
                    element
                        .factory()
                        .is_some_and(|factory| factory.name() == "fallbackswitch")
                })
                .expect("the new native capture has a device switch");
            let active = switch.property::<gst::Pad>("active-pad");
            let queue = active.peer().unwrap().parent_element().unwrap();
            let (full_tx, full) = mpsc::sync_channel(1);
            queue.connect("overrun", false, move |_| {
                let _ = full_tx.try_send(());
                None
            });
            // Retain the native source's push while its downstream leg is stalled.
            queue.set_property("max-size-buffers", 1u32);
            drop(let_opened);
            Some(full)
        } else {
            None
        };
        reached(drained).await;
        if let Some(full) = full_capture {
            full.recv_timeout(Duration::from_secs(5))
                .expect("the refused native source backed up behind its own queue");
        }
        // The old capture was idle at the swap, so this is the new one's thread.
        full.recv_timeout(Duration::from_secs(10))
            .expect("the new capture's thread is stuck in the leg");
        let branches = live.h.mix.device_branches();
        if moment == "stopping" {
            live.h.engine.inner.lock().state = StreamState::Stopping;
        }
        drop(let_drained);
        reached(closing).await;
        let mut let_closing = Some(let_closing);
        if moment != "refused" {
            drop(let_closing.take());
        }
        if moment == "closing" {
            request.as_mut().await.unwrap_err();
            // Queued after the close, so it runs once the close has begun.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
        }
        let (stopped_tx, stopped) = mpsc::channel();
        let pipeline = live.h.pipeline.clone();
        let mix = live.h.mix.clone();
        let stopper = std::thread::spawn(move || {
            for (_, branch) in branches {
                drop(branch.lock());
            }
            let _drain = crate::engine::capture_eos::Drain::begin(&pipeline);
            pipeline.send_event(gst::event::Eos::new());
            let _ = pipeline.set_state(gst::State::Null);
            if moment == "stopping" {
                mix.close(&pipeline);
            }
            let _ = stopped_tx.send(());
        });
        let finished = stopped.recv_timeout(Duration::from_secs(5)).is_ok();
        // Frees whatever waits, so a failure ends the test.
        encoder.remove_probe(stall);
        drop(let_closing);
        stopper.join().unwrap();
        if moment != "closing" {
            request.await.unwrap_err();
        }
        drop(live.h.mix.hold_turn().await);
        assert!(finished, "{moment}: the pipeline waited for the capture");
        assert_eq!(live.h.captures("C"), 0, "{moment}");
        program_stopped(&live, moment);
    }
}

#[tokio::test]
async fn audio_mix_stop_while_a_refused_capture_closes_leaves_nothing_running() {
    let live = playing();
    let mut events = subscribe(&live);
    let (_encoder, _stall) = stall_encoder(&live);
    let error = live.rebind("source", "hw:CARD=C").await.unwrap_err();
    assert!(refused_with(&error, "audio-mix-drain-timeout"), "{error:?}");
    live.h.engine.stop(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), live.h.mix.hold_turn())
        .await
        .expect("the refused capture closes once Stop flushes it");
    assert_eq!((live.h.captures("C"), switches(&mut events)), (0, 0));
    all_stopped(&live, "refused close");
}

#[tokio::test]
async fn audio_mix_queued_device_rebind_opens_nothing_once_stop_retires_the_mix() {
    let live = playing();
    let mut events = subscribe(&live);
    let turn = live.h.mix.hold_turn().await;
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    live.h.engine.stop(None).await.unwrap();
    let (opened_tx, opened) = mpsc::channel();
    live.h.pipeline.connect_element_added(move |_, element| {
        let _ = opened_tx.send(element.name());
    });
    drop(turn);
    refused_unheard(request.await, &mut events);
    assert_eq!(
        opened.try_iter().count(),
        0,
        "a retired graph opened a card"
    );
}

/// Refused even when it would be refused for its own device anyway.
#[tokio::test]
async fn audio_mix_queued_unknown_device_is_refused_as_inactive_after_stop() {
    let live = playing();
    let mut events = subscribe(&live);
    let turn = live.h.mix.hold_turn().await;
    let mut request = Box::pin(live.rebind("source", "hw:CARD=NONE"));
    assert!(!poll_once(request.as_mut()));
    live.h.engine.stop(None).await.unwrap();
    drop(turn);
    refused_unheard(request.await, &mut events);
}

#[tokio::test]
async fn audio_mix_rebind_never_touches_the_session_that_replaced_its_own() {
    for step in ["admitted", "opened", "swapped", "drained"] {
        let live = playing();
        let next = Harness::new(source_and_mic("hw:CARD=USB"));
        let mut events = subscribe(&live);
        let stall = (step == "drained").then(|| stall_encoder(&live));
        let (at_step, release) = live.h.mix.hold_at(step);
        let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        reached(at_step).await;
        let start = params(source_and_mic("hw:CARD=USB"));
        let mut retired = {
            let mut inner = live.h.engine.inner.lock();
            inner.current_params = Some(start.clone());
            inner.intent.on_operator_start(start.clone());
            inner.session.replace(next.session()).unwrap()
        };
        retired.teardown();
        drop(release);
        refused_unheard(request.await, &mut events);
        {
            let inner = live.h.engine.inner.lock();
            assert_eq!(inner.current_params.as_ref(), Some(&start), "{step}");
            assert_eq!(inner.intent.intended.as_ref(), Some(&start), "{step}");
        }
        assert_eq!(live.bound("source").await, "hw:CARD=USB", "{step}");
        assert_eq!(next.captures("USB"), 1, "{step}");
        drop(stall);
    }
}

#[tokio::test]
async fn audio_mix_disconnect_at_every_step_keeps_the_rebind_and_tells_the_others() {
    for step in STEPS {
        let live = playing();
        let mut events = subscribe(&live);
        let (at_step, release) = live.h.mix.hold_at(step);
        {
            let mut request = std::pin::pin!(live.rebind("source", "hw:CARD=C"));
            assert!(!poll_once(request.as_mut()));
            reached(at_step).await;
        }
        drop(release);
        let heard = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Event::Switch { active_input, .. } = &events.recv().await.unwrap().params {
                    return active_input.clone();
                }
            }
        })
        .await;
        assert_eq!(
            heard.as_deref(),
            Ok("source"),
            "{step}: the others hear of it"
        );
        assert_eq!(live.bound("source").await, "hw:CARD=C", "{step}");
        assert_eq!(saved_source(&live).as_deref(), Some("hw:CARD=C"), "{step}");
        assert_eq!(
            (live.h.captures("A"), live.h.captures("C")),
            (0, 1),
            "{step}"
        );
        assert_eq!(switches(&mut events), 0, "{step}: once");
    }
}

#[tokio::test]
async fn audio_mix_disconnect_from_a_refused_rebind_tells_nobody() {
    let live = playing();
    let mut events = subscribe(&live);
    let (_encoder, _stall) = stall_encoder(&live);
    let (drained, release) = live.h.mix.hold_at("drained");
    let (answered, let_go) = live.h.mix.hold_at("answered");
    {
        let mut request = std::pin::pin!(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        reached(drained).await;
    }
    drop(release);
    reached(answered).await;
    drop(let_go);
    let kept = (live.bound("source").await, saved_source(&live));
    live.h.engine.stop(None).await.unwrap();
    assert_eq!(switches(&mut events), 0, "the leg was put back");
    assert_eq!(
        kept,
        ("hw:CARD=A".to_string(), Some("hw:CARD=A".to_string()))
    );
}

#[tokio::test]
async fn audio_mix_second_rebind_waits_out_the_first_at_every_step() {
    for step in STEPS {
        let live = playing();
        let mut events = subscribe(&live);
        let (at_step, release) = live.h.mix.hold_at(step);
        let mut first = Box::pin(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(first.as_mut()));
        reached(at_step).await;
        let mut turn = Box::pin(live.h.mix.hold_turn());
        assert!(
            !poll_once(turn.as_mut()),
            "{step}: the first keeps its turn"
        );
        drop(turn);
        let mut second = Box::pin(live.rebind("source", "silence"));
        assert!(!poll_once(second.as_mut()), "{step}");
        drop(release);
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.unwrap().bound_device.as_deref(), Some("hw:CARD=C"));
        assert_eq!(second.unwrap().bound_device.as_deref(), Some("silence"));
        assert_eq!(live.bound("source").await, "silence", "{step}");
        assert_eq!(saved_source(&live), None, "{step}");
        assert_eq!(
            (live.h.captures("A"), live.h.captures("C")),
            (0, 0),
            "{step}"
        );
        assert_eq!(switches(&mut events), 2, "{step}");
    }
}

#[tokio::test]
async fn audio_mix_disconnect_while_waiting_its_turn_changes_nothing() {
    let live = playing();
    let mut events = subscribe(&live);
    let turn = live.h.mix.hold_turn().await;
    {
        let mut request = std::pin::pin!(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        // Whatever the request left running gets to wait for the turn too.
        tokio::task::yield_now().await;
    }
    tokio::task::yield_now().await;
    drop(turn);
    drop(live.h.mix.hold_turn().await);
    assert_eq!(live.bound("source").await, "hw:CARD=A");
    assert_eq!((live.h.captures("A"), live.h.captures("C")), (1, 0));
    assert_eq!(switches(&mut events), 0);
}

#[tokio::test]
async fn audio_mix_disconnected_rebind_is_not_announced_after_stop() {
    let live = playing();
    let mut events = subscribe(&live);
    let (drained, release) = live.h.mix.hold_at("drained");
    let (answered, let_go) = live.h.mix.hold_at("answered");
    {
        let mut request = std::pin::pin!(live.rebind("source", "hw:CARD=C"));
        assert!(!poll_once(request.as_mut()));
        reached(drained).await;
    }
    live.h.engine.stop(None).await.unwrap();
    drop(release);
    reached(answered).await;
    assert_eq!(switches(&mut events), 0);
    drop(let_go);
}

#[tokio::test]
async fn audio_mix_controls_are_refused_once_stop_has_begun() {
    let live = playing();
    let before = {
        let mut inner = live.h.engine.inner.lock();
        inner.state = StreamState::Stopping;
        inner.current_params.clone()
    };
    let read = live.h.engine.get_audio_mix().await;
    assert!(
        read.as_ref()
            .is_err_and(|error| refused_with(error, "audio-mix-inactive")),
        "{read:?}"
    );
    let write = live
        .h
        .engine
        .set_audio_mix(
            serde_json::from_value(json!({"inputs": [{"input_id": "source", "mute": true}]}))
                .unwrap(),
        )
        .await;
    assert!(
        write
            .as_ref()
            .is_err_and(|error| refused_with(error, "audio-mix-inactive")),
        "{write:?}"
    );
    assert_eq!(live.h.engine.inner.lock().current_params, before);
}
