//! The stopped graph must drain the physical reader, not the admitted request.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use cerastream_ipc::engine::EngineControl;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;

use super::super::harness::*;
use super::live_harness::Live;
use super::rebind::source_and_mic;
use super::rebind_guards::{poll_once, reached, refused_unheard, subscribe};

also_on_pipewire!(
    audio_mix_stop_keeps_the_physically_swapped_reader_in_program_eos,
    audio_mix_stop_cancels_the_pending_idle_splice_before_program_eos,
);

fn eos_at(pad: &gst::Pad) -> mpsc::Receiver<()> {
    let (tx, received) = mpsc::sync_channel(1);
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if info
            .event()
            .is_some_and(|evt| evt.type_() == gst::EventType::Eos)
        {
            let _ = tx.try_send(());
        }
        gst::PadProbeReturn::Ok
    })
    .unwrap();
    received
}

fn eos_program() -> (
    Live,
    gst_app::AppSink,
    mpsc::Receiver<()>,
    mpsc::Receiver<()>,
) {
    let audio = source_and_mic("hw:CARD=A");
    let h = Harness::new(audio.clone());
    let mux = h
        .pipeline
        .iterate_elements()
        .into_iter()
        .find_map(|element| {
            let element = element.unwrap();
            (element.factory()?.name() == "mpegtsmux").then_some(element)
        })
        .unwrap();
    let old_sink = mux
        .static_pad("src")
        .unwrap()
        .peer()
        .unwrap()
        .parent_element()
        .unwrap();
    mux.unlink(&old_sink);
    h.pipeline.remove(&old_sink).unwrap();
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .async_(false)
        .wait_on_eos(false)
        .build();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(|sink| {
                sink.pull_sample()
                    .map(|_| gst::FlowSuccess::Ok)
                    .map_err(|_| gst::FlowError::Eos)
            })
            .build(),
    );
    h.pipeline.add(&sink).unwrap();
    mux.link(&sink).unwrap();
    let mux_eos = eos_at(&sink.static_pad("sink").unwrap());
    let encoder_eos = eos_at(&h.encoder_sink(1));
    let live = Live::on(h, audio);
    live.h
        .engine
        .inner
        .lock()
        .session
        .as_mut()
        .unwrap()
        .program_sink = sink.clone().upcast();
    assert!(goertzel(&live.h.window(1, 200, 400), 440.0) > -30.0);
    (live, sink, mux_eos, encoder_eos)
}

async fn stop_during_splice(connected: bool) {
    let (live, sink, mux_eos, encoder_eos) = eos_program();
    let leg = live
        .h
        .pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .static_pad("sink")
        .unwrap();
    let reader = || leg.peer().unwrap().parent_element().unwrap();
    let old = reader();
    let (staged, continue_splice) =
        live.h
            .mix
            .hold_at(if connected { "draining" } else { "idle-splice" });
    let (closing, finish_rebind) = live.h.mix.hold_at("closing");
    let (retired, send_eos) = live.h.mix.hold_at("before-program-eos");
    let (drained, allow_null) = live.h.mix.hold_at("after-program-eos");
    let mut events = subscribe(&live);
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    reached(staged).await;
    let candidate = live.h.pipeline.by_name("a_cap_tee_2").unwrap();
    let old_source = old
        .static_pad("sink")
        .unwrap()
        .peer()
        .unwrap()
        .parent_element()
        .unwrap();
    let new_source = candidate
        .static_pad("sink")
        .unwrap()
        .peer()
        .unwrap()
        .parent_element()
        .unwrap();
    let c_capture = live.h.sources("C").pop().unwrap();
    assert_eq!(reader(), if connected { &candidate } else { &old }.clone());
    let requests = Arc::new(AtomicUsize::new(0));
    for tee in [&old, &candidate] {
        let requests = Arc::clone(&requests);
        tee.connect_pad_added(move |_, pad| {
            if pad.direction() == gst::PadDirection::Src {
                requests.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
    let mut stop = Box::pin(live.h.engine.stop(None));
    assert!(!poll_once(stop.as_mut()));
    reached(retired).await;
    drop(continue_splice);
    reached(closing).await;
    // C cannot be closed or removed by the rebind worker before this observation.
    let actual_reader = reader();
    let old_in_eos = old_source
        .element_flags()
        .contains(gst::ElementFlags::SOURCE);
    let candidate_in_eos = new_source
        .element_flags()
        .contains(gst::ElementFlags::SOURCE);
    drop(send_eos);
    reached(drained).await;
    let encoder_ended = encoder_eos.try_recv().is_ok();
    let program_ended = mux_eos.try_recv().is_ok() && sink.is_eos();
    let still_playing = live.h.pipeline.current_state() == gst::State::Playing;
    drop(allow_null);
    stop.await.unwrap();
    drop(finish_rebind);
    refused_unheard(request.await, &mut events);

    let expected = if connected { candidate } else { old };
    eprintln!("connected={connected} reader={} old_eos={old_in_eos} candidate_eos={candidate_in_eos} encoder_eos={encoder_ended} program_eos={program_ended} playing={still_playing}", actual_reader.name());
    assert_eq!(
        actual_reader, expected,
        "retirement must prevent the pending idle splice"
    );
    assert!(
        encoder_ended && program_ended && still_playing,
        "connected encoder and mux output must receive EOS before NULL"
    );
    assert_eq!(
        (old_in_eos, candidate_in_eos),
        (!connected, connected),
        "only the physical reader should participate in EOS"
    );
    assert_eq!(
        requests.load(Ordering::Relaxed),
        0,
        "no tee requests after retirement"
    );
    assert_eq!(live.h.pipeline.current_state(), gst::State::Null);
    assert_eq!(c_capture.current_state(), gst::State::Null);
    assert_eq!(
        live.h.captures("C"),
        0,
        "Stop or the losing job disposes of C"
    );
    assert!(
        live.h.capturing().is_empty(),
        "neither native nor bridged capture may restart"
    );
}

#[tokio::test]
async fn audio_mix_stop_keeps_the_physically_swapped_reader_in_program_eos() {
    stop_during_splice(true).await;
}

#[tokio::test]
async fn audio_mix_stop_cancels_the_pending_idle_splice_before_program_eos() {
    stop_during_splice(false).await;
}

#[tokio::test]
async fn audio_mix_stop_drains_past_an_unread_capture_recovering_at_eos() {
    let (live, sink, mux_eos, encoder_eos) = eos_program();
    let a = live
        .h
        .pipeline
        .by_name("a_cap_0")
        .unwrap()
        .downcast::<gst::Bin>()
        .unwrap();
    let c_tee = || live.h.pipeline.by_name("a_cap_tee_2").unwrap();
    let leg = live
        .h
        .pipeline
        .by_name("a_in_vol_0")
        .unwrap()
        .static_pad("sink")
        .unwrap();
    let (_, a_branch) = live
        .h
        .mix
        .device_branches()
        .into_iter()
        .find(|(serial, _)| *serial == 0)
        .unwrap();
    let initial = live.h.sources("A").pop().unwrap();
    let (swapped, finish_drain) = live.h.mix.hold_at("draining");
    let (readied, enter_eos) = live.h.mix.hold_at("before-program-eos");
    let (mut drained, finish_stop) = live.h.mix.hold_at("after-program-eos");
    let mut events = subscribe(&live);
    let mut request = Box::pin(live.rebind("source", "hw:CARD=C"));
    assert!(!poll_once(request.as_mut()));
    reached(swapped).await;
    assert_eq!(leg.peer().unwrap().parent_element().unwrap(), c_tee());

    let (opening, in_factory) = tokio::sync::oneshot::channel();
    let (resume_recovery, recovering) = mpsc::channel::<()>();
    live.h.on_source_open("A", move || {
        opening.send(()).unwrap();
        let _ = recovering.recv();
    });
    // Same snapshot and branch operation as an already-admitted actuator rebuild.
    let rebuild = tokio::task::spawn_blocking(move || a_branch.lock().rebuild());
    reached(in_factory).await;
    assert_eq!(initial.current_state(), gst::State::Null);

    let (held, in_push) = mpsc::sync_channel(1);
    let (resume_source, source_held) = mpsc::channel::<()>();
    let source_held = parking_lot::Mutex::new(Some(source_held));
    let (replacement, added) = tokio::sync::oneshot::channel();
    let replacement = parking_lot::Mutex::new(Some(replacement));
    a.connect_element_added(move |_, element| {
        if !element.is::<gst::Bin>() {
            return;
        }
        let Some(replacement) = replacement.lock().take() else {
            return;
        };
        let src = element
            .clone()
            .downcast::<gst::Bin>()
            .unwrap()
            .iterate_sources()
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        let held = held.clone();
        let wait = source_held.lock().take().unwrap();
        let wait = parking_lot::Mutex::new(Some(wait));
        src.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let receipt = wait.lock().take();
                if let Some(wait) = receipt {
                    held.try_send(()).unwrap();
                    let _ = wait.recv();
                }
                gst::PadProbeReturn::Remove
            })
            .unwrap();
        replacement.send(src).unwrap();
    });

    let mut stop = Box::pin(live.h.engine.stop(None));
    assert!(!poll_once(stop.as_mut()));
    reached(readied).await;
    assert!(!a.element_flags().contains(gst::ElementFlags::SOURCE));
    drop(resume_recovery);
    let recovered = tokio::time::timeout(Duration::from_secs(5), added)
        .await
        .unwrap()
        .unwrap();
    in_push
        .recv_timeout(Duration::from_secs(5))
        .expect("the replacement native source is inside its streaming push");
    let unread_source_flag = a.element_flags().contains(gst::ElementFlags::SOURCE);
    assert_eq!(leg.peer().unwrap().parent_element().unwrap(), c_tee());
    drop(enter_eos);
    let before_release = tokio::time::timeout(
        Duration::from_millis(super::super::super::teardown::DRAIN_EOS_MS),
        &mut drained,
    )
    .await
    .is_ok();
    let encoder_ended = encoder_eos.try_recv().is_ok();
    let program_ended = mux_eos.try_recv().is_ok() && sink.is_eos();
    let still_playing = live.h.pipeline.current_state() == gst::State::Playing;
    drop(resume_source);
    if !before_release {
        reached(drained).await;
    }
    rebuild.await.unwrap().unwrap();
    drop(finish_drain);
    drop(finish_stop);
    stop.await.unwrap();
    refused_unheard(request.await, &mut events);
    assert_eq!(recovered.current_state(), gst::State::Null);
    assert!(live.h.capturing().is_empty());
    assert_eq!(live.h.captures("C"), 0);
    eprintln!("unread_source_flag={unread_source_flag} eos_while_held={before_release} encoder_eos={encoder_ended} program_eos={program_ended} playing={still_playing}");
    assert!(
        before_release,
        "Stop EOS waited for the unread recovering native source"
    );
    assert!(
        !unread_source_flag,
        "recovery must not re-enroll an unread program bin at EOS entry"
    );
    assert!(
        encoder_ended && program_ended && still_playing,
        "the physically connected encoder and mux must receive EOS before NULL"
    );
}
