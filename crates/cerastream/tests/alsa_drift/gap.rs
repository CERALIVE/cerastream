use std::sync::{Arc, Mutex};

use gst::prelude::*;
use gstreamer as gst;

use super::{alsa_drift, watchdog};

#[test]
fn capture_resumes_on_the_program_timeline_after_a_gap() {
    gst::init().unwrap();
    let packet = gst::ClockTime::from_mseconds(60);
    let gap = gst::ClockTime::from_mseconds(200);
    let resume = 8;
    let clock = gstreamer_check::TestClock::with_start_time(gst::ClockTime::ZERO);
    let pipeline = gst::Pipeline::new();
    pipeline.use_clock(Some(&clock));
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(gst::ClockTime::ZERO);

    let capture = gstreamer_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .caps(
            &"audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=2"
                .parse::<gst::Caps>()
                .unwrap(),
        )
        .build();
    let program_clock = clock.clone();
    // Advance on the streaming thread, not when buffers are queued in appsrc.
    capture
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let pts = info.buffer().unwrap().pts().unwrap();
            let outage = if pts >= packet * resume {
                gap
            } else {
                gst::ClockTime::ZERO
            };
            program_clock.set_time(pts + packet + outage);
            gst::PadProbeReturn::Ok
        });
    let adapter = alsa_drift::source(capture.clone().upcast()).unwrap();
    let pcm = timestamps(&adapter, "src");
    let convert = encode_element("audioconvert");
    let encoder = encode_element("opusenc");
    let parse = encode_element("opusparse");
    let mux = encode_element("mpegtsmux");
    let demux = encode_element("tsdemux");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    let opus = timestamps(&sink, "sink");
    let sink_pad = sink.static_pad("sink").unwrap();
    demux.connect_pad_added(move |_, pad| {
        pad.link(&sink_pad).unwrap();
    });
    pipeline
        .add_many([&adapter, &convert, &encoder, &parse, &mux, &demux, &sink])
        .unwrap();
    gst::Element::link_many([&adapter, &convert, &encoder, &parse, &mux, &demux]).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();

    for index in 0..resume * 2 {
        let mut buffer = gst::Buffer::from_mut_slice(vec![0u8; 2880 * 8]);
        let data = buffer.get_mut().unwrap();
        // The capture sample counter is contiguous despite the missing wall time.
        data.set_pts(packet * index);
        data.set_duration(packet);
        capture.push_buffer(buffer).unwrap();
    }
    capture.end_of_stream().unwrap();
    let message = watchdog::finish_capture(&pipeline, &clock, gst::ClockTime::from_seconds(2), 0);
    assert!(
        matches!(message.view(), gst::MessageView::Eos(_)),
        "{message:?}"
    );

    let pcm = pcm.lock().unwrap();
    let opus = opus.lock().unwrap();
    assert_eq!(pcm.len(), usize::try_from(resume * 2).unwrap());
    let resumed_pcm = pcm[usize::try_from(resume).unwrap()];
    assert!(
        opus.len() >= 40,
        "missing muxed Opus: {} buffers",
        opus.len()
    );
    let max_opus_step = opus.windows(2).map(|pts| pts[1] - pts[0]).max().unwrap();
    println!("resumed PCM PTS: {resumed_pcm}; largest muxed Opus PTS step: {max_opus_step}");
    assert_eq!(resumed_pcm, packet * resume + gap);
    for (index, step) in pcm.windows(2).enumerate() {
        let expected = if u64::try_from(index + 1).unwrap() == resume {
            packet + gap
        } else {
            packet
        };
        assert_eq!(step[1] - step[0], expected, "PCM packet {}", index + 1);
    }
    assert!(
        max_opus_step
            .nseconds()
            .abs_diff(gap.nseconds() + 20_000_000)
            <= 20_000_000,
        "muxed Opus lost the program-clock gap: {max_opus_step}"
    );
    assert_eq!(
        opus.windows(2)
            .filter(|pts| pts[1] - pts[0] > packet)
            .count(),
        1,
        "muxed Opus must preserve exactly one gap"
    );
}

fn encode_element(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory).build().unwrap()
}

fn timestamps(element: &gst::Element, pad: &str) -> Arc<Mutex<Vec<gst::ClockTime>>> {
    let timestamps = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&timestamps);
    element
        .static_pad(pad)
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(pts) = info.buffer().unwrap().pts() {
                observed.lock().unwrap().push(pts);
            }
            gst::PadProbeReturn::Ok
        });
    timestamps
}
