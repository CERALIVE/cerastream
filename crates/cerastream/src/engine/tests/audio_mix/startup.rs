use super::*;
use gst::ClockTime as Time;

#[test]
fn delayed_pad_arriving_first_cannot_skip_the_undelayed_track() {
    let _backend = OnPipeWire::new();
    let h = Harness::new(serde_json::json!({"inputs":[
        {"input_id":"hw:CARD=A","tracks":[1],"delay_ms":1500},
        {"input_id":"hw:CARD=B","tracks":[1]}
    ]}));
    // Make the delayed pad win the race. Withhold only the first 100 ms
    // of the other input, well before the measurement window.
    h.pipeline
        .by_name("a_in_queue_1_1")
        .unwrap()
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, |_, info| {
            if info.buffer().unwrap().pts().unwrap() < Time::from_mseconds(100) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Remove
            }
        });
    h.play();
    let early = h.window(1, 200, 1200);
    assert!(goertzel(&early, 1000.0) > -30.0, "undelayed input missing");
    absent(&early, 400.0, "delayed input started early");
    let later = h.window(1, 1700, 2400);
    assert!(goertzel(&later, 400.0) > -30.0);
    assert!(goertzel(&later, 1000.0) > -30.0);
}

#[test]
fn pipewire_mix_starts_with_capture_not_elapsed_setup_time() {
    let _backend = OnPipeWire::new();
    let h = Harness::new(serde_json::json!({"codec":"aac","inputs":[
        {"input_id":"hw:CARD=A","tracks":[1]},
        {"input_id":"spare","silent":true,"tracks":[1]}
    ]}));
    // A timeout before the first input used to produce nine buffers at
    // 0..80 ms, then a 480-frame buffer stamped 0..100 ms. Pin the
    // scheduling rule even when the host delivers the first input early.
    let mixer = h.pipeline.by_name("a_mix_1").unwrap();
    assert_eq!(
        mixer.property::<gstreamer_base::AggregatorStartTimeSelection>("start-time-selection"),
        gstreamer_base::AggregatorStartTimeSelection::First
    );
    // Two empty 1,024-frame packets preceded HDMI sound on the board.
    let input = h.pipeline.by_name("cerastream-program-audio-0").unwrap();
    let remaining = AtomicUsize::new(2048);
    input
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let b = info.buffer_mut().unwrap().make_mut();
            let n = remaining.load(Ordering::Relaxed).min(b.size() / 4);
            b.map_writable().unwrap().as_mut_slice()[..n * 4].fill(0);
            if remaining.fetch_sub(n, Ordering::Relaxed) == n {
                gst::PadProbeReturn::Remove
            } else {
                gst::PadProbeReturn::Ok
            }
        });
    let (tx, rx) = mpsc::channel();
    let encoder = h.encoder_sink(1);
    assert_eq!(
        encoder.parent_element().unwrap().factory().unwrap().name(),
        "voaacenc"
    );
    encoder.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let b = info.buffer().unwrap();
        let _ = tx.send((b.pts().unwrap(), b.duration().unwrap(), left_channel(b)));
        gst::PadProbeReturn::Ok
    });
    // The program clock runs throughout capture discovery and open.
    thread::sleep(Duration::from_millis(150));
    h.play();
    let mut spans = Vec::new();
    let mut pcm = Vec::new();
    while pcm.len() < 24000 {
        let (pts, duration, samples) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        spans.push((pts, duration, samples.len()));
        pcm.extend(samples);
    }
    let file = h.finish_capture();
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-i"])
        .arg(file.0)
        .args(["-map", "0:a:0", "-f", "s16le", "-"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let decoded = output.stdout.as_chunks::<4>().0;
    assert!(decoded.len() > 16000);
    let quiet = [0, 2].map(|i| {
        decoded
            .iter()
            .take_while(|f| i16::from_le_bytes([f[i], f[i + 1]]).unsigned_abs() <= 8)
            .count()
    });
    let leading = pcm.iter().take_while(|x| x.abs() <= 8.0 / 32768.0).count();
    eprintln!(
        "PCM quiet {leading}, AAC quiet {quiet:?}, first {:?}",
        spans[0]
    );
    assert!(spans[0].0 >= Time::from_mseconds(100), "rebased to zero");
    for pair in spans.windows(2) {
        let (pts, duration, frames) = pair[0];
        assert_eq!(pts + duration, pair[1].0);
        let expected = Time::SECOND.mul_div_floor(frames as u64, 48000).unwrap();
        assert!(duration.nseconds().abs_diff(expected.nseconds()) <= 1);
    }
    assert!(leading <= 1600 && quiet.into_iter().all(|n| n <= 1600));
    assert!(goertzel(&pcm[4800..], 400.0) > -30.0);
}
