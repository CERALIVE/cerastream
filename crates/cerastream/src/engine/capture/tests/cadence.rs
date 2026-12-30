use super::*;
use gstreamer_check::Harness;

const CAPS: &str = "video/x-raw,format=GRAY8,width=4,height=4,framerate=60000/1001";
// Consecutive capture timestamps from the first drop burst, shifted by 9400 periods.
const BURST: [u64; 12] = [
    141719197, 158398614, 175083906, 191772489, 208608489, 225167906, 241815198, 258506198,
    275190490, 291910197, 308551198, 325242906,
];

fn frame(ns: u64) -> gst::Buffer {
    let mut b = gst::Buffer::with_size(16).unwrap();
    let w = b.get_mut().unwrap();
    w.set_pts(gst::ClockTime::from_nseconds(ns));
    w.set_duration(gst::ClockTime::from_nseconds(16_683_333));
    b
}

fn make_rate(output: &str, stabilized: bool) -> gst::Element {
    use cerastream_core::graph::ElementSpec;
    gst::init().unwrap();
    let mut graph = GraphSpec::new();
    graph.push(ElementSpec::new("videorate"));
    graph.push(ElementSpec::caps(output));
    graph.link(0, 1);
    if stabilized {
        super::super::prepare_capture_leg(&graph)
            .unwrap()
            .elements
            .remove(0)
    } else {
        gst::ElementFactory::make("videorate").build().unwrap()
    }
}

#[derive(Debug, PartialEq)]
struct Selection {
    counters: (u64, u64),
    pictures: Vec<(u8, gst::ClockTime)>,
}

fn select(input: &str, output: &str, times: &[u64], stabilized: bool) -> Selection {
    let element = make_rate(output, stabilized);
    let mut harness = Harness::with_element(&element, Some("sink"), Some("src"));
    harness.set_caps_str(input, output);
    for (id, ns) in times.iter().enumerate() {
        let mut b = frame(*ns);
        b.get_mut().unwrap().map_writable().unwrap().as_mut_slice()[0] = u8::try_from(id).unwrap();
        harness.push(b).unwrap();
    }
    let mut pictures = Vec::new();
    while let Some(b) = harness.try_pull() {
        pictures.push((b.map_readable().unwrap().as_slice()[0], b.pts().unwrap()));
    }
    Selection {
        counters: (element.property("drop"), element.property("duplicate")),
        pictures,
    }
}

fn push_times(input: &str, output: &str, times: &[u64], stabilized: bool) -> (u64, u64) {
    select(input, output, times, stabilized).counters
}

#[test]
fn forward_correction_never_reverses_a_capture_burst() {
    gst::init().unwrap();
    let mut cadence = Cadence {
        rate: Some(gst::Fraction::new(60, 1)),
        ..Default::default()
    };
    let mut previous = 0;
    for ns in [
        0, 16_166_667, 16_166_667, 16_300_000, 16_500_000, 33_333_333,
    ] {
        let mut b = frame(ns);
        b.get_mut()
            .unwrap()
            .set_dts(gst::ClockTime::from_nseconds(ns));
        cadence.adjust(&mut b);
        let out = b.pts().unwrap().nseconds();
        assert!(out >= previous && out.abs_diff(ns) <= 500_000);
        assert_eq!(b.pts(), b.dts());
        previous = out;
    }
}

#[test]
fn a_gap_buffer_is_not_a_picture_or_a_new_anchor() {
    gst::init().unwrap();
    let mut cadence = Cadence {
        rate: Some(gst::Fraction::new(60, 1)),
        ..Default::default()
    };
    cadence.adjust(&mut frame(0));
    let mut gap = frame(16_700_000);
    gap.get_mut().unwrap().set_flags(gst::BufferFlags::GAP);
    cadence.adjust(&mut gap);
    assert_eq!(gap.pts().unwrap().nseconds(), 16_700_000);
    let mut next = frame(33_500_000);
    cadence.adjust(&mut next);
    assert_eq!(next.pts().unwrap().nseconds(), 33_500_000);
}

#[test]
fn same_rate_removes_the_jitter_pair_but_preserves_gap_filling() {
    let raw = push_times(CAPS, CAPS, &BURST, false);
    let filtered = push_times(CAPS, CAPS, &BURST, true);
    assert_eq!(raw.0, 1);
    assert_eq!(filtered, (0, raw.1 - 1));
    let mut gap = BURST.to_vec();
    gap.extend([391_975_906, 408_659_239, 425_342_572]);
    assert_eq!(push_times(CAPS, CAPS, &gap, true), (0, filtered.1 + 3));
}

#[test]
fn conversion_keeps_the_original_selection() {
    for fraction in ["30000/1001", "7013/234", "60/1"] {
        let target = CAPS.replace("60000/1001", fraction);
        let raw = select(CAPS, &target, &BURST, false);
        if fraction != "60/1" {
            assert!(raw.counters.0 > 0);
        }
        assert!(!raw.pictures.is_empty());
        assert_eq!(raw, select(CAPS, &target, &BURST, true));
    }
}

#[test]
fn reopened_legs_and_renegotiated_rates_have_independent_anchors() {
    let leg = || {
        let rate = make_rate(CAPS, true);
        let mut harness = Harness::with_element(&rate, Some("sink"), Some("src"));
        harness.set_caps_str(CAPS, CAPS);
        let pad = rate.static_pad("sink").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            tx.send(info.buffer().unwrap().pts().unwrap().nseconds())
                .unwrap();
            gst::PadProbeReturn::Ok
        })
        .unwrap();
        (harness, pad, rx)
    };
    let (mut a, sink, observed) = leg();
    let (mut b, _, second) = leg();
    a.push(frame(0)).unwrap();
    b.push(frame(100_000)).unwrap();
    a.push(frame(16_700_000)).unwrap();
    b.push(frame(16_800_000)).unwrap();
    assert_eq!(observed.try_iter().collect::<Vec<_>>(), [0, 16_683_333]);
    assert_eq!(second.try_iter().collect::<Vec<_>>(), [100_000, 16_783_333]);

    // Update the upstream caps too, or the harness replays its old rate on every push.
    a.set_caps_str(&CAPS.replace("60000/1001", "60/1"), CAPS);
    a.push(frame(33_400_000)).unwrap();
    a.push(frame(50_100_000)).unwrap();
    assert_eq!(
        observed.try_iter().collect::<Vec<_>>(),
        [33_400_000, 50_100_000]
    );
    a.set_caps_str(CAPS, CAPS);
    a.push(frame(66_800_000)).unwrap();
    a.push(frame(83_500_000)).unwrap();
    assert_eq!(
        observed.try_iter().collect::<Vec<_>>(),
        [66_800_000, 83_483_333]
    );

    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    assert!(sink.send_event(gst::event::Gap::new(
        gst::ClockTime::from_mseconds(90),
        None
    )));
    a.push(frame(100_250_000)).unwrap();
    assert_eq!(observed.try_recv(), Ok(100_250_000));
    assert!(sink.send_event(gst::event::FlushStart::new()));
    assert!(sink.send_event(gst::event::FlushStop::new(true)));
    assert!(sink.send_event(gst::event::StreamStart::new("rejoin")));
    assert!(sink.send_event(gst::event::Caps::new(&CAPS.parse().unwrap())));
    assert!(sink.send_event(gst::event::Segment::new(&segment)));
    a.push(frame(0)).unwrap();
    a.push(frame(16_900_000)).unwrap();
    assert_eq!(observed.try_iter().collect::<Vec<_>>(), [0, 16_683_333]);
}

#[test]
fn source_discontinuity_missing_pts_and_drift_reanchor_without_memory_copy() {
    gst::init().unwrap();
    let mut cadence = Cadence {
        rate: Some(gst::Fraction::new(60, 1)),
        ..Default::default()
    };
    cadence.adjust(&mut frame(0));
    let mut next = frame(16_700_000);
    let held = next.clone();
    cadence.adjust(&mut next);
    assert_eq!(next.pts().unwrap().nseconds(), 16_666_667);
    assert_eq!(held.pts().unwrap().nseconds(), 16_700_000);
    assert_eq!(held.peek_memory(0).as_ptr(), next.peek_memory(0).as_ptr());
    let mut reset = frame(33_500_000);
    reset
        .get_mut()
        .unwrap()
        .set_flags(gst::BufferFlags::DISCONT);
    cadence.adjust(&mut reset);
    assert_eq!(reset.pts().unwrap().nseconds(), 33_500_000);
    cadence.adjust(&mut gst::Buffer::new());
    let mut after = frame(50_200_000);
    cadence.adjust(&mut after);
    assert_eq!(after.pts().unwrap().nseconds(), 50_200_000);
    for i in 1..=1200 {
        let ns = 50_200_000 + i * 16_690_000;
        let mut b = frame(ns);
        cadence.adjust(&mut b);
        assert!(b.pts().unwrap().nseconds().abs_diff(ns) <= 500_000);
    }
}
