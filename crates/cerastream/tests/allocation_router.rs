#[path = "../src/engine/allocation_router/mod.rs"]
mod allocation_router;

#[path = "allocation_router/hardware.rs"]
mod hardware;

use gst::prelude::*;
use gstreamer as gst;

#[test]
#[ignore = "requires an idle RK3588 board and BOARD_ALLOCATION_CHARACTERIZATION=1"]
fn hardware_router_serves_initial_inactive_and_rebound_pads() {
    assert_eq!(
        std::env::var("BOARD_ALLOCATION_CHARACTERIZATION").as_deref(),
        Ok("1")
    );
    gst::init().unwrap();
    for codec in ["mpph264enc", "mpph265enc"] {
        let pipeline = gst::Pipeline::new();
        let switch = gst::ElementFactory::make("fallbackswitch")
            .name("video_switch")
            .property("auto-switch", false)
            .build()
            .unwrap();
        let queue = gst::ElementFactory::make("queue").build().unwrap();
        let encoder = gst::ElementFactory::make(codec).build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        pipeline
            .add_many([&switch, &queue, &encoder, &sink])
            .unwrap();
        gst::Element::link_many([&switch, &queue, &encoder, &sink]).unwrap();
        let caps: gst::Caps = "video/x-raw,format=NV12,width=3840,height=2160,framerate=60000/1001"
            .parse()
            .unwrap();
        let first = switch.request_pad_simple("sink_%u").unwrap();
        let second = switch.request_pad_simple("sink_%u").unwrap();
        let router =
            allocation_router::AllocationRouter::install(&pipeline, &encoder, &caps, (640, 360))
                .unwrap();
        pipeline.set_state(gst::State::Paused).unwrap();
        switch.set_property("active-pad", &first);
        let rebound = switch.request_pad_simple("sink_%u").unwrap();
        let mut pools = Vec::new();
        for pad in [&first, &second, &rebound] {
            let mut query = gst::query::Allocation::new(Some(&caps), true);
            assert!(pad.query(&mut query), "{codec} {}", pad.name());
            let pool = query.allocation_pools().next().unwrap().0.unwrap();
            assert!(pools.iter().all(|previous| previous != &pool));
            println!(
                "{codec} {} pool={pool:?} params={:?}",
                pad.name(),
                query.allocation_params().collect::<Vec<_>>()
            );
            pools.push(pool);
        }
        router.close();
        let mut query = gst::query::Allocation::new(Some(&caps), true);
        assert!(!first.query(&mut query));
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
