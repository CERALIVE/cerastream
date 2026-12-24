//! An SRT input waits in front of the input switches for its whole latency. Stop has to
//! end the program without playing that wait first.

use super::*;
use crate::engine::teardown::DRAIN_EOS_MS;
use crate::engine::LEG_A;
use cerastream_ipc::messages::StreamState;
use std::time::Instant;

fn on_eos(pad: &gst::Pad, seen: impl Fn() + Send + Sync + 'static) {
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if info
            .event()
            .is_some_and(|event| event.type_() == gst::EventType::Eos)
        {
            seen();
        }
        gst::PadProbeReturn::Ok
    })
    .unwrap();
}

fn ends(program: &Program, sounds: usize) -> mpsc::Receiver<(String, Instant)> {
    let (ended, ends) = mpsc::channel();
    let mut pads = program.in_session(|session| {
        let mux = session.pipeline.by_name("mux").unwrap();
        mux.sink_pads()
    });
    assert_eq!(pads.len(), 1 + sounds, "one picture and every sound");
    pads.push(program.in_session(|session| session.program_sink.static_pad("sink").unwrap()));
    for pad in pads {
        let (ended, name) = (ended.clone(), pad.name().to_string());
        on_eos(&pad, move || {
            let _ = ended.send((name.clone(), Instant::now()));
        });
    }
    ends
}

fn assert_ended_in_time(ends: &mpsc::Receiver<(String, Instant)>, sounds: usize, stopped: Instant) {
    let ends: Vec<_> = ends
        .try_iter()
        .map(|(pad, at)| (pad, at.duration_since(stopped)))
        .collect();
    assert_eq!(ends.len(), 2 + sounds, "not every stream ended: {ends:?}");
    let limit = Duration::from_millis(DRAIN_EOS_MS);
    assert!(ends.iter().all(|(_, after)| *after < limit), "{ends:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_the_picture_and_the_sound_in_time() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    program.wait_for_sound(Sound::Tone, "the publisher is heard");
    let ends = ends(&program, 1);
    let stopped = Instant::now();
    program.stop().await;
    assert_ended_in_time(&ends, 1, stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_every_track_of_a_mix_in_time() {
    let gateway = Gateway::publishing();
    let mut request = params("srt");
    request.audio = serde_json::from_value(json!({"codec": "opus", "inputs": [
        {"input_id": "embedded", "tracks": [1, 2]},
        {"input_id": "quiet", "tracks": [1], "silent": true},
    ]}))
    .unwrap();
    let program = Program::start_with(gateway.port, request, None)
        .await
        .unwrap();
    program.wait_for_sound(Sound::Tone, "the publisher is heard");
    let ends = ends(&program, 2);
    let stopped = Instant::now();
    program.stop().await;
    assert_ended_in_time(&ends, 2, stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_right_after_start_ends_in_time() {
    let gateway = Gateway::publishing();
    let program = Program::try_start(gateway.port).await.unwrap();
    let ends = ends(&program, 1);
    let stopped = Instant::now();
    program.stop().await;
    assert_ended_in_time(&ends, 1, stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_does_not_wait_for_blocked_idle_inputs() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    // Negotiate both otherwise cold producers before blocking their queues.
    // Keep both requests alive through Stop without putting either on air.
    let requests = [LEG_A.0, LEG_B.0].map(|id| {
        program.in_session(|session| session.pattern(id).unwrap().start(session.native.steps()))
    });
    for request in &requests {
        request.wait(|| Ok(())).await.unwrap();
    }
    let blocked = [LEG_A.0, LEG_B.0].map(|id| {
        let output =
            program.in_session(|session| session.leg_pad(id).unwrap().peer().expect("its queue"));
        let (full, blocked) = mpsc::channel();
        output
            .parent_element()
            .unwrap()
            .connect("overrun", false, move |_| {
                let _ = full.send(());
                None
            });
        output
            .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        blocked
    });
    for blocked in blocked {
        blocked
            .recv_timeout(BOUND)
            .expect("the idle input fills its queue");
    }
    let ends = ends(&program, 1);
    let stopped = Instant::now();
    program.stop().await;
    assert_ended_in_time(&ends, 1, stopped);
}

/// The first element of this kind from `pad` on.
fn next(mut pad: gst::Pad, factory: &str) -> gst::Element {
    loop {
        let element = pad.parent_element().unwrap();
        if element.factory().unwrap().name() == factory {
            return element;
        }
        pad = element.static_pad("src").unwrap().peer().unwrap();
    }
}

/// A queue that hears from below that the program has ended drops what it holds, and never
/// answers a question among that. A decoder that asked it would wait for good, and so would
/// its close, and Stop.
#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_while_a_closing_decoder_waits_for_an_answer() {
    let gateway = Gateway::publishing();
    let mut program = Program::start(&gateway).await;
    program.wait_for_sound(Sound::Tone, "the publisher is heard");
    program.end_ticks();
    let unit = program.unit();
    let decode = unit
        .children()
        .into_iter()
        .find(|part| part.name().starts_with("srt_audio_") && part.name().ends_with("_decode"))
        .unwrap();
    let decoded = decode.src_pads().remove(0);
    let decoder = decoded.downcast::<gst::GhostPad>().unwrap().target();
    let queue = next(unit.output("audio").unwrap().peer().unwrap(), "queue");
    let switch = queue.static_pad("src").unwrap().peer().unwrap();
    let output = next(switch, "fallbackswitch").static_pad("src").unwrap();

    // One sound is held on its way out of the switch. Behind it, the decoder's own thread
    // asks, unless it already had a question of its own.
    let hold = Arc::new(parking_lot::Mutex::new(None));
    let (ask, asked) = mpsc::channel();
    let holding = Arc::clone(&hold);
    queue
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
            let waits = info.query().is_some_and(|query| query.is_serialized());
            if waits && holding.lock().is_some() {
                let _ = ask.send(());
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    let (stay, held) = mpsc::channel();
    decoder
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, {
            let (hold, output) = (Arc::clone(&hold), output.clone());
            move |decoder, _| {
                if hold.lock().is_none() {
                    let (stay, block) = (stay.clone(), gst::PadProbeType::BLOCK);
                    *hold.lock() =
                        output.add_probe(block | gst::PadProbeType::BUFFER, move |_, _| {
                            let _ = stay.send(());
                            gst::PadProbeReturn::Ok
                        });
                    return gst::PadProbeReturn::Ok;
                }
                decoder.peer_query(&mut gst::query::Drain::new());
                gst::PadProbeReturn::Remove
            }
        })
        .unwrap();
    held.recv_timeout(BOUND).expect("a sound is held");
    asked.recv_timeout(BOUND).expect("the queue is asked");
    let closed = program.engine.kept_capture.close(&decode);
    assert!(!closed, "the decoder waits for its answer");

    // The sound goes on once the picture has ended.
    let mux = program.in_session(|session| session.pipeline.by_name("mux").unwrap());
    let picture = mux.sink_pads().into_iter().find(|pad| {
        let caps = pad.current_caps().unwrap();
        caps.structure(0).unwrap().name().starts_with("video/")
    });
    on_eos(&picture.unwrap(), move || {
        let block = hold.lock().take();
        if let Some(block) = block {
            output.remove_probe(block);
        }
    });
    program.stop().await;
}

/// Only Stop drops what waits. A change goes on with the same stream, so its viewers
/// still get those pictures.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_change_still_plays_the_pictures_that_wait() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    program.wait_for_sound(Sound::Tone, "the publisher is heard");
    let output =
        program.in_session(|session| session.switch.as_ref().unwrap().static_pad("src").unwrap());
    let owner = Arc::downgrade(&program.engine);
    let (played, pictures) = mpsc::channel();
    output
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let engine = owner.upgrade();
            let retired = engine
                .and_then(|engine| engine.inner.try_lock().map(|inner| inner.session.is_none()));
            if retired == Some(true) {
                let _ = played.send(());
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    let change = ChangeConfigParams {
        resolution: Some("1280x720".into()),
        ..Default::default()
    };
    let result = program.engine.change_config(change).await.unwrap();
    assert_eq!(result.phase, ConfigChangePhase::Applied, "{result:?}");
    let played = pictures.try_iter().count();
    eprintln!("{played} waiting pictures were played");
    assert!(played > 5, "only {played} waiting pictures were played");
    program.stop().await;
}

/// A picture that is replaced while it starts closes with a frame still waiting in front of
/// the switch. Stop waits for that close, so it must not wait for that frame.
#[tokio::test(flavor = "multi_thread")]
async fn stop_right_after_a_starting_test_picture_was_replaced_ends_in_time() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    let (sent, mut waits) = tokio::sync::mpsc::unbounded_channel();
    program
        .in_session(|session| session.leg_pad(LEG_B.0).unwrap().peer().expect("its queue"))
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = sent.send(());
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    {
        let replaced = program.switch(LEG_B.0);
        tokio::pin!(replaced);
        tokio::select! {
            biased;
            result = &mut replaced => panic!("on air before its first frame: {result:?}"),
            frame = waits.recv() => frame.unwrap(),
        }
        let (replaced, newer) = tokio::join!(replaced, program.switch(SRT_LEG));
        newer.unwrap();
        assert!(replaced.is_err());
    }
    let ends = ends(&program, 1);
    let stopped = Instant::now();
    program.stop().await;
    assert_ended_in_time(&ends, 1, stopped);
}

/// The flush that ends a frame's wait can come while that frame is still on its way into
/// the switch. It begins to wait only afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_that_waits_after_the_flush_does_not_hold_stop() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    let input = program.in_session(|session| session.leg_pad(LEG_B.0).unwrap().clone());
    let (flushed, flushes) = mpsc::channel();
    let flush = gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH;
    input
        .add_probe(flush, move |_, info| {
            if let Some(gst::EventView::FlushStart(_)) = info.event().map(|event| event.view()) {
                let _ = flushed.send(());
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    // The switch calls this for the first frame, after it let that in and before the frame
    // waits. The second flush says that the first one is over.
    let (entered, mut enters) = tokio::sync::mpsc::unbounded_channel();
    let (again, flushed_again) = mpsc::channel();
    let first = parking_lot::Mutex::new(Some(flushes));
    input.connect_notify(Some("is-healthy"), move |_, _| {
        let turn = first.lock().take();
        if let Some(flushes) = turn {
            let _ = entered.send(());
            let _ = flushes.recv_timeout(Duration::from_secs(1));
            let _ = again.send(flushes.recv_timeout(Duration::from_secs(1)).is_ok());
        }
    });
    {
        let replaced = program.switch(LEG_B.0);
        tokio::pin!(replaced);
        tokio::select! {
            biased;
            result = &mut replaced => panic!("on air before its first frame: {result:?}"),
            frame = enters.recv() => frame.unwrap(),
        }
        let (replaced, newer) = tokio::join!(replaced, program.switch(SRT_LEG));
        newer.unwrap();
        assert!(replaced.is_err());
    }
    let repeated = flushed_again.recv_timeout(BOUND);
    assert_eq!(repeated, Ok(true), "a later pick would wait for the frame");
    let ends = ends(&program, 1);
    let stopped = Instant::now();
    program.stop().await;
    assert_ended_in_time(&ends, 1, stopped);
}

/// Nothing but the teardown frees a blocked output, so it must not wait for the picture that
/// is stuck in there on its way out.
#[tokio::test(flavor = "multi_thread")]
async fn stop_does_not_wait_for_a_test_picture_stuck_in_a_blocked_output() {
    let gateway = Gateway::publishing();
    let program = Program::start(&gateway).await;
    program.switch(LEG_B.0).await.unwrap();
    let blocked = BlockedOutput::of(&program.engine);
    // The blocked output shows no picture of the next input, so the answer takes a while.
    program.switch(SRT_LEG).await.unwrap();
    let stopped = tokio::time::timeout(BOUND, program.engine.stop(None)).await;
    let state = program.engine.inner.lock().state;
    // A teardown that waits for the output after all can end now.
    drop(blocked);
    assert_eq!(state, StreamState::Idle, "{stopped:?}");
}
