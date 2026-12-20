use super::*;
use cerastream_core::switching::SwitchGraph;
use std::time::Duration;

#[path = "picture_shape_scale.rs"]
mod scale;

fn downstream(element: &gst::Element, factory: &str) -> gst::Pad {
    assert_eq!(element.factory().unwrap().name(), factory);
    element.static_pad("src").unwrap().peer().unwrap()
}

fn check_switch(graph: &SwitchGraph, heads: &[gst::Element], caps: &str) {
    let expected = caps.parse::<gst::Caps>().unwrap();
    let switch = graph
        .pipeline()
        .iterate_recurse()
        .into_iter()
        .map(Result::unwrap)
        .find(|e| e.factory().unwrap().name() == "fallbackswitch")
        .unwrap();
    assert_eq!(switch.sink_pads().len(), heads.len());
    assert!(!switch.property::<bool>("auto-switch"));
    assert_eq!(switch.property::<u64>("timeout"), 200_000_000);
    for (index, head) in heads.iter().enumerate() {
        assert!(head.property::<bool>("is-live"));
        let convert = downstream(head, "videotestsrc").parent_element().unwrap();
        let scale = downstream(&convert, "videoconvert")
            .parent_element()
            .unwrap();
        assert!(scale.property::<bool>("add-borders"), "input {index}");
        let rate = downstream(&scale, "videoscale").parent_element().unwrap();
        let filter = downstream(&rate, "videorate").parent_element().unwrap();
        assert_eq!(
            filter.property::<gst::Caps>("caps"),
            expected,
            "input {index}"
        );
        let queue = downstream(&filter, "capsfilter").parent_element().unwrap();
        let pad = downstream(&queue, "queue");
        assert_eq!(pad.parent_element().unwrap(), switch);
        assert_eq!(pad.property::<u32>("priority"), index as u32);
        assert_eq!(pad.name(), format!("sink_{index}"));
    }
    let queue = downstream(&switch, "fallbackswitch")
        .parent_element()
        .unwrap();
    let sink = downstream(&queue, "queue").parent_element().unwrap();
    assert_eq!(sink.factory().unwrap().name(), "fakesink");
    assert!(!sink.property::<bool>("sync"));
    assert!(!sink.property::<bool>("async"));
    assert_eq!(graph.pipeline().children().len(), heads.len() * 6 + 3);
}

pub(super) fn switch_sequence() {
    // A returning source gets a new leg after Stop. Use different complete
    // caps on the rebuild so a cached first filter cannot satisfy this check.
    let ids = ["one", "two", "three", "return"];
    for (count, caps) in [
        (2, SQUARE),
        (3, SQUARE),
        (
            4,
            "video/x-raw,format=I420,pixel-aspect-ratio=1/1,width=1280,height=720,framerate=25/1",
        ),
    ] {
        let heads: Vec<_> = ids[..count]
            .iter()
            .map(|id| {
                gst::ElementFactory::make("videotestsrc")
                    .name(*id)
                    .property("is-live", true)
                    .build()
                    .unwrap()
            })
            .collect();
        let mut builder = SwitchGraph::builder(caps).timeout_ms(200).encoder(false);
        for head in &heads {
            builder = builder.add_leg(&head.name(), head.clone());
        }
        let graph = builder.build().unwrap();
        check_switch(&graph, &heads, caps);
        graph.play(Duration::from_secs(5)).unwrap();
        assert_eq!(graph.active_id().as_deref(), Some("one"));
        for &id in ids[..count].iter().chain(["one"].iter()) {
            graph.set_active(id).unwrap();
            assert_eq!(graph.active_id().as_deref(), Some(id));
            check_switch(&graph, &heads, caps);
        }
        graph.stop();
        assert_eq!(graph.pipeline().current_state(), gst::State::Null);
        assert!(graph.drain_bus_errors().is_empty());
    }
}

#[test]
fn every_switch_input_keeps_its_scaler_and_exact_filter_after_stop() {
    gst::init().unwrap();
    switch_sequence();
}

#[test]
fn switch_input_drop_and_return_update_only_the_selected_clock() {
    gst::init().unwrap();
    let graph = SwitchGraph::builder(SQUARE)
        .encoder(false)
        .add_test_pattern("one", "white")
        .unwrap()
        .add_test_pattern("two", "black")
        .unwrap()
        .build()
        .unwrap();
    let (send, received) = std::sync::mpsc::channel();
    let switch = graph
        .pipeline()
        .iterate_recurse()
        .into_iter()
        .map(Result::unwrap)
        .find(|e| e.factory().unwrap().name() == "fallbackswitch")
        .unwrap();
    switch
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = send.send(());
            gst::PadProbeReturn::Ok
        });
    graph.start_dropping("two");
    let bound = Duration::from_secs(5);
    graph.play(bound).unwrap();
    let deadline = std::time::Instant::now() + bound;
    let next = || {
        received
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap()
    };
    for _ in 0..5 {
        next();
    }
    assert!(graph.leg_idle_ms("one").unwrap().is_finite());
    assert_eq!(graph.leg_idle_ms("two"), Some(f64::INFINITY));
    graph.stop_dropping("two");
    while graph.leg_idle_ms("two") == Some(f64::INFINITY) {
        next();
    }
    assert!(graph.leg_idle_ms("two").unwrap().is_finite());
    graph.stop();
    assert!(graph.drain_bus_errors().is_empty());
}
