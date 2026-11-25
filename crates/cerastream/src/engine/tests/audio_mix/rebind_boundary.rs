//! Cutover at the promised encoder timestamp, including a separately held output.
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::{json, Value};

use super::super::harness::*;
use super::live_harness::Live;
use super::rebind::{always_audible, encoder_window};
use super::rebind_guards::{poll_once, reached, refused_with};

also_on_pipewire!(
    audio_mix_rebind_at_500_plus_300_has_no_old_pcm_at_reply,
    audio_mix_rebind_refuses_while_the_second_affected_encoder_is_held,
);

fn delayed_camera() -> Value {
    json!({"delay_ms": 300, "inputs": [
        {"input_id": "source", "device": "hw:CARD=A", "tracks": [1, 2], "delay_ms": 500},
        {"input_id": "hw:CARD=B", "tracks": [3]}
    ]})
}

struct EncoderHold(gst::Pad, Option<gst::PadProbeId>);

impl Drop for EncoderHold {
    fn drop(&mut self) {
        if let Some(probe) = self.1.take() {
            self.0.remove_probe(probe);
        }
    }
}

fn silence_at_reply(rx: &mpsc::Receiver<Timed>, reply: u64, track: u8) {
    let end = reply + 100_000_000;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut count = 0;
    let mut max_pcm = 0.0f64;
    let mut previous = reply;
    loop {
        let chunk = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("encoder advances through the post-reply boundary");
        if chunk.start_ns >= end {
            break;
        }
        for (index, pcm) in chunk.samples.into_iter().enumerate() {
            let at = chunk.start_ns + u64::try_from(index).unwrap() * 1_000_000_000 / 48_000;
            if (reply..end).contains(&at) {
                assert!(
                    at >= previous && at - previous <= 20_834,
                    "Track {track} is missing boundary PCM at {at}ns after {previous}ns"
                );
                max_pcm = max_pcm.max(pcm.abs());
                previous = at;
                count += 1;
            }
        }
    }
    assert!(
        (4799..=4801).contains(&count),
        "Track {track}: {count} boundary samples"
    );
    assert!(
        max_pcm <= 1.0 / 32768.0,
        "Track {track} retained old PCM at the reply boundary: {max_pcm}"
    );
    eprintln!("Track {track} at reply {reply}ns: {count} contiguous samples, max PCM {max_pcm}");
}

#[tokio::test]
async fn audio_mix_rebind_at_500_plus_300_has_no_old_pcm_at_reply() {
    let live = Live::new(delayed_camera());
    let (one, two, mic) = (
        live.h.encoder_input(1),
        live.h.encoder_input(2),
        live.h.encoder_input(3),
    );
    // The encoder can already hold samples timestamped after an early reply.
    // Verify the old tone without consuming those samples from the boundary receivers.
    for track in [live.h.encoder_input(1), live.h.encoder_input(2)] {
        assert!(goertzel(&encoder_window(&track, 1_200_000_000, 1_700_000_000), 440.0) > -30.0);
    }
    let from = live.h.running_ns();
    let result = live.rebind("source", "silence").await.unwrap();
    let reply = live.h.running_ns();
    assert_eq!(result.bound_device.as_deref(), Some("silence"));
    silence_at_reply(&one, reply, 1);
    silence_at_reply(&two, reply, 2);
    always_audible(
        &encoder_window(&mic, from, reply + 1_000_000_000),
        1000.0,
        "unaffected mic across the +300 ms drain",
    );
    live.same_pipeline();
}

#[tokio::test]
async fn audio_mix_rebind_refuses_while_the_second_affected_encoder_is_held() {
    let audio = delayed_camera();
    let h = Harness::new(audio.clone());
    // Use the real encoders but independent sinks so a held encoder does not
    // also stop the other tracks at a shared mux.
    for track in 1..=3 {
        let encoder = h.encoder_sink(track).parent_element().unwrap();
        let parser = encoder
            .static_pad("src")
            .unwrap()
            .peer()
            .unwrap()
            .parent_element()
            .unwrap();
        let src = parser.static_pad("src").unwrap();
        let mux = src.peer().unwrap();
        src.unlink(&mux).unwrap();
        mux.parent_element().unwrap().release_request_pad(&mux);
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        h.pipeline.add(&sink).unwrap();
        src.link(&sink.static_pad("sink").unwrap()).unwrap();
    }
    let live = Live::on(h, audio);
    let (one, mic) = (live.h.encoder_input(1), live.h.encoder_input(3));
    assert!(goertzel(&encoder_window(&one, 1_200_000_000, 1_700_000_000), 440.0) > -30.0);
    let second = live.h.encoder_sink(2);
    let (held, entered) = mpsc::sync_channel(1);
    let probe = second
        .add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
            move |_, _| {
                let _ = held.try_send(());
                gst::PadProbeReturn::Ok
            },
        )
        .unwrap();
    let second = EncoderHold(second, Some(probe));
    entered
        .recv_timeout(Duration::from_secs(5))
        .expect("second affected encoder is held");

    let mut request = Box::pin(live.rebind("source", "silence"));
    let (draining, release) = live.h.mix.hold_at("draining");
    assert!(!poll_once(request.as_mut()));
    reached(draining).await;
    let from = live.h.running_ns();
    drop(release);
    let first = encoder_window(&one, from + 900_000_000, from + 1_000_000_000);
    assert!(
        (4799..=4801).contains(&first.len())
            && first.iter().all(|sample| sample.abs() <= 1.0 / 32768.0),
        "the first affected encoder crossed the old tail while the second was held: {} samples",
        first.len()
    );
    let outcome = tokio::time::timeout(Duration::from_secs(6), request).await;
    let refused = live.h.running_ns();
    drop(second);

    let error = outcome
        .expect("a held encoder must return a bounded refusal")
        .expect_err("the first encoder alone cannot authorize a successful reply");
    assert!(refused_with(&error, "audio-mix-drain-timeout"), "{error:?}");
    assert_eq!(
        live.bound("source").await,
        "hw:CARD=A",
        "the current session restores the old binding"
    );
    let restored = encoder_window(&one, refused + 900_000_000, refused + 1_400_000_000);
    assert!(
        goertzel(&restored, 440.0) > -30.0,
        "the restored capture reaches the first encoder"
    );
    always_audible(
        &encoder_window(&mic, from, refused + 100_000_000),
        1000.0,
        "mic during the second encoder's hold",
    );
    eprintln!(
        "Track 1 crossed the tail with {} silent samples before the held Track 2 refused and restored",
        first.len()
    );
    live.same_pipeline();
}
