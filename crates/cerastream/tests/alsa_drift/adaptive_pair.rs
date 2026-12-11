use std::sync::mpsc;

use gst::prelude::*;

use super::{gst, time_for, Capture};

const RATE: u64 = 48_000;
const FRAMES: u64 = RATE / 10;
const GAP_PACKET: u64 = 143;
const LOST: u64 = RATE / 5;

#[derive(Clone, Copy, Debug)]
enum Pause {
    FixedNs(u64),
    CaptureClock,
}

#[test]
fn reported_loss_is_invisible_to_adaptive_compensation() {
    let mut failures = Vec::new();
    for skew in [-550, 550] {
        let intact = adaptive_trace(skew, None);
        let rate_before_gap = intact
            .commands
            .iter()
            .rev()
            .find(|&&(packet, _)| packet < GAP_PACKET)
            .unwrap()
            .1;
        assert_eq!((rate_before_gap - 48_000).signum(), skew.signum());
        for pause in [
            Pause::FixedNs(50_000_000),
            Pause::FixedNs(350_000_000),
            Pause::CaptureClock,
        ] {
            let loss = adaptive_trace(skew, Some(pause));
            let shift = loss.end - intact.end;
            if loss.commands != intact.commands
                || loss.pcm != intact.pcm
                || shift != time_for(LOST, RATE)
            {
                failures.push(format!(
                    "{skew:+} ppm, {pause:?}: frames {} vs {}, end shift {shift}, rate commands match: {}",
                    loss.pcm.len() / 8,
                    intact.pcm.len() / 8,
                    loss.commands == intact.commands,
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

struct Trace {
    commands: Vec<(u64, i32)>,
    pcm: Vec<u8>,
    end: gst::ClockTime,
}

fn adaptive_trace(skew: i32, pause: Option<Pause>) -> Trace {
    let capture = Capture::new(gst::ClockTime::ZERO);
    let bin = capture.source.parent_element().unwrap().parent().unwrap();
    let rate = bin
        .downcast::<gst::Bin>()
        .unwrap()
        .iterate_elements()
        .into_iter()
        .map(Result::unwrap)
        .find(|element| {
            element
                .factory()
                .is_some_and(|factory| factory.name() == "capssetter")
        })
        .unwrap();
    let (send, receive) = mpsc::channel();
    rate.connect_notify(Some("caps"), move |rate, _| {
        let caps = rate.property::<gst::Caps>("caps");
        send.send(caps.structure(0).unwrap().get::<i32>("rate").unwrap())
            .unwrap();
    });
    let mut trace = Trace {
        commands: Vec::new(),
        pcm: Vec::new(),
        end: gst::ClockTime::ZERO,
    };
    let frequency = u64::try_from(1_000_000 + skew).unwrap();
    for packet in 0..550 {
        let pause = pause.filter(|_| packet >= GAP_PACKET);
        let offset = packet * FRAMES + if pause.is_some() { LOST } else { 0 };
        let dense_end = time_for((packet + 1) * FRAMES, RATE).nseconds();
        let wall = match pause {
            Some(Pause::CaptureClock) => {
                time_for(offset + FRAMES, RATE).nseconds() * 1_000_000 / frequency
            }
            Some(Pause::FixedNs(pause)) => dense_end * 1_000_000 / frequency + pause,
            None => dense_end * 1_000_000 / frequency,
        };
        capture.clock.set_time(gst::ClockTime::from_nseconds(wall));
        let pcm = (packet * FRAMES..(packet + 1) * FRAMES)
            .flat_map(|frame| {
                let sample = ((frame % 89) as f32 - 44.0) / 64.0;
                [sample, -sample].into_iter().flat_map(f32::to_le_bytes)
            })
            .collect();
        capture.push_pcm_on_clock(
            time_for(offset, RATE),
            offset,
            pcm,
            time_for(FRAMES, RATE),
            pause.is_some() && packet == GAP_PACKET,
        );
        trace
            .commands
            .extend(receive.try_iter().map(|rate| (packet, rate)));
        trace.collect(&capture);
    }
    capture.event(gst::event::Eos::new());
    trace
        .commands
        .extend(receive.try_iter().map(|rate| (550, rate)));
    trace.collect(&capture);
    trace
}

impl Trace {
    fn collect(&mut self, capture: &Capture) {
        for buffer in capture.pcm.try_iter() {
            self.end = buffer.pts().unwrap() + buffer.duration().unwrap();
            self.pcm
                .extend_from_slice(buffer.map_readable().unwrap().as_slice());
        }
    }
}
