use super::*;
use crate::engine::audio_bridge;
use gst::ClockTime as Time;

#[tokio::test]
async fn video_latency_does_not_redistribute_the_program_clock() {
    gst::init().unwrap();
    let program = gst::Pipeline::new();
    let video = gst_app::AppSrc::builder()
        .is_live(true)
        .caps(&gst::Caps::builder("video/x-raw").build())
        .build();
    program.add(&video).unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let seen = calls.clone();
    program.connect_do_latency(move |_| {
        seen.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    let bus = program.bus().unwrap();
    bus.post(gst::message::Latency::builder().src(&video).build())
        .unwrap();
    // EOS fences the preceding message without a sleep.
    bus.post(gst::message::Eos::new()).unwrap();
    let events = EventBus::new();
    let mut received = events.subscribe();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let worker = thread::spawn(move || {
        bus_loop(
            bus,
            Some(events),
            StreamingLevelTap::default(),
            CaptureErrorRouter::default(),
            done,
        );
    });
    let eos = tokio::time::timeout(Duration::from_secs(2), received.recv()).await;
    stop.store(true, Ordering::Release);
    worker.join().unwrap();
    eos.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[test]
fn late_microphone_latency_reaches_a_running_mix() {
    gst::init().unwrap();
    let program = gst::parse::launch(
        "audiotestsrc is-live=true wave=silence samplesperbuffer=480 ! \
         audio/x-raw,format=S16LE,rate=48000,channels=2 ! \
         audiomixer name=mix latency=10000000 ignore-inactive-pads=true ! \
         appsink name=out async=false processing-deadline=0",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    audio_bridge::fix_clock(&program);
    let out = program
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let mic = audio_bridge::program_source(&program, "microphone")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let bus = program.bus().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let worker = thread::spawn(move || {
        bus_loop(
            bus,
            None,
            StreamingLevelTap::default(),
            CaptureErrorRouter::default(),
            done,
        );
    });
    program.set_state(gst::State::Playing).unwrap();
    let pull = || out.try_pull_sample(Time::SECOND).expect("live mix");
    for _ in 0..12 {
        pull();
    }
    // An existing receiver advertises the previous capture's latency,
    // not appsrc's unconfigured maximum of zero.
    mic.set_latency(Time::from_mseconds(10), Time::NONE);
    program.add(&mic).unwrap();
    mic.link(&program.by_name("mix").unwrap()).unwrap();
    mic.sync_state_with_parent().unwrap();
    // Reopening capture reuses a negotiated program pad. A freshly
    // requested pad would itself invalidate the mixer's latency cache.
    let mut silence = gst::Buffer::from_mut_slice(vec![0u8; 480 * 4]);
    let b = silence.make_mut();
    b.set_pts(program.current_running_time().unwrap());
    b.set_duration(Time::from_mseconds(10));
    mic.push_buffer(silence).unwrap();
    for _ in 0..12 {
        pull();
    }
    let delay = Time::from_mseconds(48);
    let (sent, received) = std::sync::mpsc::channel();
    mic.static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
            if let Some(gst::EventView::Latency(event)) = info.event().map(|event| event.view()) {
                if event.latency() >= delay {
                    sent.send(()).unwrap();
                    return gst::PadProbeReturn::Remove;
                }
            }
            gst::PadProbeReturn::Ok
        });
    let join = program.current_running_time().unwrap();
    mic.set_latency(delay, Time::NONE);
    // The first capture already contains history the mix has sent.
    // Mark the first complete packet captured after joining, not that history.
    let quantum = Time::from_nseconds(21_333_333);
    for i in 0..=3 {
        let due = join + quantum * i;
        let wait = due.saturating_sub(program.current_running_time().unwrap());
        thread::sleep(Duration::from(wait));
        let value = if i == 3 { 1234i16 } else { 0 };
        let mut packet = gst::Buffer::from_mut_slice(value.to_le_bytes().repeat(2048));
        let b = packet.make_mut();
        b.set_pts(due - delay);
        b.set_duration(quantum);
        mic.push_buffer(packet).unwrap();
    }
    mic.end_of_stream().unwrap();
    let frames: usize = (0..30)
        .map(|_| {
            let sample = pull();
            let pcm = sample.buffer().unwrap().map_readable().unwrap();
            pcm.as_slice()
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|frame| frame[..2] == 1234i16.to_le_bytes())
                .count()
        })
        .sum();
    stop.store(true, Ordering::Release);
    worker.join().unwrap();
    program.set_state(gst::State::Null).unwrap();
    let updated = received.try_recv();
    assert_eq!(
        frames, 1024,
        "late microphone lost samples; latency: {updated:?}"
    );
    updated.expect("the program redistributed the new latency");
}
