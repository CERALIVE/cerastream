use super::*;

#[test]
fn capture_cadence_before_videorate_keeps_the_encoder_memory_proposal() {
    let h = Harness::new();
    let rate = gst::ElementFactory::make("videorate").build().unwrap();
    let filter = gst::ElementFactory::make("capsfilter")
        .property("caps", &h.caps)
        .build()
        .unwrap();
    h.pipeline.add_many([&rate, &filter]).unwrap();
    rate.link(&filter).unwrap();
    filter.static_pad("src").unwrap().link(&h.input).unwrap();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    h.router
        .route
        .contract
        .switch
        .set_property("active-pad", &h.input);
    let mut capture_caps = h.caps.clone();
    capture_caps
        .make_mut()
        .structure_mut(0)
        .unwrap()
        .set("framerate", gst::Fraction::new(60000, 1001));
    let sink = rate.static_pad("sink").unwrap();
    assert!(sink.send_event(gst::event::StreamStart::new("capture-rate")));
    assert!(sink.send_event(gst::event::Caps::new(&capture_caps)));
    let mut query = gst::query::Allocation::new(Some(&capture_caps), true);
    assert!(
        sink.query(&mut query),
        "source cadence does not change the required memory layout"
    );
    assert_eq!(query.caps(), Some(capture_caps.as_ref()));
    assert!(query.allocation_pools().next().unwrap().0.is_some());
    assert_eq!(query.allocation_params().len(), 1);
    assert!(query.find_allocation_meta::<video::VideoMeta>().is_some());
}

#[test]
fn videorate_preserves_the_full_proposal_and_increases_minimum() {
    let h = Harness::new();
    let rate = gst::ElementFactory::make("videorate").build().unwrap();
    h.pipeline.add(&rate).unwrap();
    rate.static_pad("src").unwrap().link(&h.input).unwrap();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    h.router
        .route
        .contract
        .switch
        .set_property("active-pad", &h.input);
    let sink = rate.static_pad("sink").unwrap();
    assert!(sink.send_event(gst::event::StreamStart::new("rate-proposal")));
    assert!(sink.send_event(gst::event::Caps::new(&h.caps)));
    let query = h.allocation(&sink);
    let (pool, _, min, max) = query.allocation_pools().next().unwrap();
    assert!(pool.is_some());
    assert_eq!((min, max), (3, 0));
    assert_eq!(query.allocation_params().len(), 1);
    assert!(query.find_allocation_meta::<video::VideoMeta>().is_some());
}
