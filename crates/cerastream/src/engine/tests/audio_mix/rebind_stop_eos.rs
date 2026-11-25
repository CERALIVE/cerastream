//! The stopped graph must drain the physical reader, not the admitted request.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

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

async fn stop_during_splice(connected: bool) {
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
    assert_eq!(
        (old_in_eos, candidate_in_eos),
        (!connected, connected),
        "only the physical reader should participate in EOS"
    );
    assert!(
        encoder_ended && program_ended && still_playing,
        "connected encoder and mux output must receive EOS before NULL"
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
