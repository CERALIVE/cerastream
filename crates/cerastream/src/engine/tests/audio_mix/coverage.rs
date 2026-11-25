use cerastream_core::switching::DEFAULT_AUDIO_CAPS;

use crate::engine::audio_mix_tests::harness::PipelineStop;

use super::*;

const CARD: &str = "hw:CARD=A";

fn ns(frames: u64) -> u64 {
    frames * 1_000_000_000 / 48_000
}

/// Run the real leg's post-delay probe with PCM whose sample clock we control.
fn measured_leg(buffers: &[(u64, u64)]) -> MixGraph {
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let _stop = PipelineStop(pipeline.clone());
    let source = gstreamer_app::AppSrc::builder()
        .caps(&DEFAULT_AUDIO_CAPS.parse().unwrap())
        .format(gst::Format::Time)
        .build();
    let volume = make("volume").unwrap();
    let delay = make("identity").unwrap();
    let tee = make("tee").unwrap();
    let sink = make("fakesink").unwrap();
    pipeline
        .add_many([source.upcast_ref(), &volume, &delay, &tee, &sink])
        .unwrap();
    gst::Element::link_many([source.upcast_ref(), &volume, &delay, &tee, &sink]).unwrap();
    let leg = Leg::new(
        "source",
        CARD.into(),
        &[1],
        source.static_pad("src").unwrap(),
        &volume,
        delay.static_pad("src").unwrap(),
        &tee,
    )
    .unwrap();
    let bus = pipeline.bus().unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    for &(first, frames) in buffers {
        let mut buffer = gst::Buffer::with_size(usize::try_from(4 * frames).unwrap()).unwrap();
        let buffer_mut = buffer.get_mut().unwrap();
        buffer_mut.set_pts(gst::ClockTime::from_nseconds(ns(first)));
        buffer_mut.set_duration(gst::ClockTime::from_nseconds(ns(frames)));
        source.push_buffer(buffer).unwrap();
    }
    source.end_of_stream().unwrap();
    let finished = bus
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(2),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("queued PCM finished crossing the leg probe");
    assert_eq!(finished.type_(), gst::MessageType::Eos, "{finished:?}");
    let capture = Capture {
        serial: 0,
        tee,
        bin: None,
        branch: None,
        device_since: Arc::default(),
    };
    MixGraph {
        captures: BTreeMap::from([(CARD.into(), capture)]),
        legs: vec![leg],
        ..MixGraph::default()
    }
}

#[test]
fn a_short_hole_does_not_belong_to_the_selected_card() {
    // 48 kHz PCM from [200, 300) and [310, 400) ms: exactly 480 frames absent.
    let graph = measured_leg(&[(9600, 4800), (14880, 4320)]);
    assert_eq!(
        graph.card_between(320_000_000, 390_000_000).as_deref(),
        Some(CARD)
    );
    assert_eq!(
        graph.card_between(270_000_000, 370_000_000),
        None,
        "the 10 ms hole must not be attributed to the selected card"
    );
}

#[test]
fn contiguous_pcm_can_round_down_one_nanosecond_at_a_buffer_join() {
    let (first, frames) = (9602, 4801);
    let second = first + frames;
    assert_eq!(ns(second) - (ns(first) + ns(frames)), 1);
    let graph = measured_leg(&[(first, frames), (second, 4800)]);
    assert_eq!(
        graph.card_between(270_000_000, 370_000_000).as_deref(),
        Some(CARD),
        "independent PTS and duration truncation is not missing PCM"
    );
}
