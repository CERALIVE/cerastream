use std::sync::{Arc, Mutex};

use gst::prelude::*;
use gstreamer as gst;

use super::{alsa_drift, watchdog};

#[test]
fn capture_resumes_on_the_program_timeline_after_a_gap() {
    capture_timeline(Capture::Gap);
}

#[test]
fn downstream_stall_with_intact_pcm_does_not_create_a_gap() {
    capture_timeline(Capture::Stall);
}

#[test]
fn interruption_without_reported_sample_loss_does_not_shift_pts() {
    capture_timeline(Capture::UnreportedGap);
}

#[test]
fn resampling_drain_stays_before_the_gap_even_with_downstream_delay() {
    capture_timeline(Capture::ResampledGapWithStall);
}

enum Capture {
    Gap,
    Stall,
    UnreportedGap,
    ResampledGapWithStall,
}

fn capture_timeline(case: Capture) {
    gst::init().unwrap();
    let packet = gst::ClockTime::from_mseconds(60);
    let gap = gst::ClockTime::from_mseconds(200);
    let capture_loss = matches!(case, Capture::Gap | Capture::ResampledGapWithStall);
    let source_pause = !matches!(case, Capture::Stall);
    let rate = if matches!(case, Capture::ResampledGapWithStall) {
        24_000
    } else {
        48_000
    };
    let packet_frames = rate * 60 / 1000;
    let expected_gap = if capture_loss {
        gap
    } else {
        gst::ClockTime::ZERO
    };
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
            &format!("audio/x-raw,format=F32LE,layout=interleaved,rate={rate},channels=2")
                .parse::<gst::Caps>()
                .unwrap(),
        )
        .build();
    let program_clock = clock.clone();
    // Count packet time on the streaming thread, not when appsrc queues buffers.
    capture
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let buffer = info.buffer().unwrap();
            let capture_gap =
                if source_pause && buffer.pts() == Some(packet * resume + expected_gap) {
                    gap
                } else {
                    gst::ClockTime::ZERO
                };
            program_clock.set_time(program_clock.time() + packet + capture_gap);
            gst::PadProbeReturn::Ok
        });
    let adapter = alsa_drift::source(capture.clone().upcast()).unwrap();
    let pcm = Arc::new(Mutex::new(Vec::new()));
    let witnessed = Arc::clone(&pcm);
    let adapter_pad = adapter.static_pad("src").unwrap();
    adapter_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let buffer = info.buffer().unwrap();
        witnessed
            .lock()
            .unwrap()
            .push((buffer.pts().unwrap(), buffer.duration().unwrap()));
        gst::PadProbeReturn::Ok
    });
    let stall = match case {
        Capture::Gap | Capture::UnreportedGap => None,
        Capture::Stall => Some((packet * (resume - 1), gap)),
        Capture::ResampledGapWithStall => {
            Some((gst::ClockTime::ZERO, gst::ClockTime::from_mseconds(70)))
        }
    };
    if let Some((at, amount)) = stall {
        let program_clock = clock.clone();
        adapter_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let buffer = info.buffer().unwrap();
            if (at == gst::ClockTime::ZERO && buffer.offset() == 0) || buffer.pts() == Some(at) {
                program_clock.set_time(program_clock.time() + amount);
            }
            gst::PadProbeReturn::Ok
        });
    }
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
        let mut buffer =
            gst::Buffer::from_mut_slice(vec![0u8; usize::try_from(packet_frames * 8).unwrap()]);
        let data = buffer.get_mut().unwrap();
        let skipped = if index >= resume {
            expected_gap
        } else {
            gst::ClockTime::ZERO
        };
        let first_frame = index * packet_frames + rate * skipped.mseconds() / 1000;
        data.set_offset(first_frame);
        data.set_offset_end(first_frame + packet_frames);
        data.set_pts(packet * index + skipped);
        if capture_loss && index == resume {
            data.set_flags(gst::BufferFlags::DISCONT);
        }
        data.set_duration(packet);
        capture.push_buffer(buffer).unwrap();
    }
    capture.end_of_stream().unwrap();
    let message = watchdog::finish_capture(&pipeline, &clock, gst::ClockTime::from_seconds(2), 0);
    assert!(
        matches!(message.view(), gst::MessageView::Eos(_)),
        "{message:?}"
    );
    assert_eq!(
        clock.time(),
        packet * (resume * 2)
            + if source_pause {
                gap
            } else {
                gst::ClockTime::ZERO
            }
            + stall.map_or(gst::ClockTime::ZERO, |(_, amount)| amount),
        "fixture did not inject the requested pause"
    );

    let pcm = pcm.lock().unwrap();
    let opus = opus.lock().unwrap();
    let old_end = pcm[0].0 + packet * resume;
    let resumed_pts = old_end + expected_gap;
    if rate == 48_000 {
        assert_eq!(pcm.len(), usize::try_from(resume * 2).unwrap());
        assert_eq!(
            pcm[usize::try_from(resume).unwrap()].0,
            packet * resume + expected_gap
        );
    }
    assert!(
        opus.len() >= 40,
        "missing muxed Opus: {} buffers",
        opus.len()
    );
    let max_opus_step = opus.windows(2).map(|pts| pts[1] - pts[0]).max().unwrap();
    println!(
        "expected resumed PCM PTS: {resumed_pts}; largest muxed Opus PTS step: {max_opus_step}"
    );
    let mut gaps = 0;
    for step in pcm.windows(2) {
        let (pts, duration) = step[0];
        let (next, _) = step[1];
        if next != pts + duration && capture_loss {
            assert_eq!(next, pts + duration + expected_gap, "wrong PCM gap");
            // The non-passthrough filter can round the drain by one 48 kHz frame.
            let drain_tolerance = if rate == 48_000 { 0 } else { 20_834 };
            assert!(
                (pts + duration).nseconds().abs_diff(old_end.nseconds()) <= drain_tolerance,
                "gap starts before old PCM drained: {} instead of {old_end}",
                pts + duration
            );
            if rate != 48_000 {
                assert!(
                    duration < packet,
                    "expected the old filter tail before the gap"
                );
            }
            gaps += 1;
        } else {
            assert_eq!(next, pts + duration, "unexpected PCM gap at {next}");
        }
    }
    assert_eq!(
        gaps,
        usize::from(capture_loss),
        "missing PCM gap at {resumed_pts}"
    );
    assert!(
        max_opus_step
            .nseconds()
            .abs_diff(expected_gap.nseconds() + 20_000_000)
            <= 20_000_000,
        "muxed Opus lost the program-clock gap: {max_opus_step}"
    );
    assert_eq!(
        opus.windows(2)
            .filter(|pts| pts[1] - pts[0] > packet)
            .count(),
        usize::from(capture_loss),
        "muxed Opus must preserve only the capture gap"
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
