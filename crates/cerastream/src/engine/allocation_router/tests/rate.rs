use super::*;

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
