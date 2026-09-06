use super::*;
use gstreamer_video as video;
use std::sync::atomic::{AtomicUsize, Ordering};

mod lifetime;
mod rate;
mod validation;
use video::prelude::*;

struct Harness {
    pipeline: gst::Pipeline,
    router: Arc<AllocationRouter>,
    caps: gst::Caps,
    input: gst::Pad,
    calls: Arc<AtomicUsize>,
}

impl Harness {
    fn new() -> Self {
        Self::with_query_hook(|| {})
    }

    fn with_query_hook(hook: impl Fn() + Send + Sync + 'static) -> Self {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let switch = gst::ElementFactory::make("fallbackswitch")
            .property("auto-switch", false)
            .build()
            .unwrap();
        let queue = gst::ElementFactory::make("queue").build().unwrap();
        let encoder = gst::ElementFactory::make("identity").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        pipeline
            .add_many([&switch, &queue, &encoder, &sink])
            .unwrap();
        gst::Element::link_many([&switch, &queue, &encoder, &sink]).unwrap();
        let caps: gst::Caps = "video/x-raw,format=NV12,width=64,height=64,framerate=30/1"
            .parse()
            .unwrap();
        let input = switch.request_pad_simple("sink_%u").unwrap();
        let encoder_sink = encoder.static_pad("sink").unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        encoder_sink.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
            if !info.mask.contains(gst::PadProbeType::PUSH) {
                return gst::PadProbeReturn::Ok;
            }
            let Some(query) = info.query_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            let gst::QueryViewMut::Allocation(query) = query.view_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            count.fetch_add(1, Ordering::SeqCst);
            hook();
            let caps = query.caps().unwrap().to_owned();
            let allocator = gst::Allocator::find(None).unwrap();
            let pool = video::VideoBufferPool::new();
            let mut config = pool.config();
            config.set_params(Some(&caps), 6144, 0, 0);
            config.set_allocator(Some(&allocator), Some(&gst::AllocationParams::default()));
            config.add_option("GstBufferPoolOptionVideoAlignment");
            config.set_video_alignment(&video::VideoAlignment::new(0, 0, 0, 0, &[0; 4]));
            pool.set_config(config).unwrap();
            query.add_allocation_pool(Some(&pool), 6144, 2, 0);
            query.add_allocation_param(Some(&allocator), gst::AllocationParams::default());
            let meta = gst::Structure::builder("video-meta")
                .field("padding-top", 0u32)
                .field("padding-bottom", 0u32)
                .field("padding-left", 0u32)
                .field("padding-right", 0u32)
                .build();
            query.add_allocation_meta::<video::VideoMeta>(Some(&meta));
            query.structure_mut().set("proposal-marker", 73u32);
            gst::PadProbeReturn::Handled
        });
        let contract = Contract {
            switch,
            encoder,
            sink: encoder_sink,
            caps: caps.clone(),
            allocator_type: Some(gst::Allocator::static_type()),
            edges: vec![(
                queue.static_pad("src").unwrap(),
                queue.static_pad("src").unwrap().peer().unwrap(),
            )],
            tee: None,
            filters: Vec::new(),
        };
        let router = Arc::new(AllocationRouter::attach(contract).unwrap());
        Self {
            pipeline,
            router,
            caps,
            input,
            calls,
        }
    }

    fn allocation(&self, pad: &gst::Pad) -> gst::query::Allocation<gst::Query> {
        let mut query = gst::query::Allocation::new(Some(&self.caps), true);
        assert!(pad.query(&mut query));
        query
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.router.close();
        self.pipeline.set_state(gst::State::Null).unwrap();
    }
}

#[test]
fn active_inactive_and_future_pads_get_fresh_complete_proposals() {
    let h = Harness::new();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let switch = &h.router.route.contract.switch;
    switch.set_property("active-pad", &h.input);
    let inactive = switch.request_pad_simple("sink_%u").unwrap();
    let a = h.allocation(&h.input);
    let b = h.allocation(&inactive);
    assert_ne!(
        a.allocation_pools().next().unwrap().0,
        b.allocation_pools().next().unwrap().0
    );
    assert_eq!(
        b.structure()
            .unwrap()
            .get::<u32>("proposal-marker")
            .unwrap(),
        73
    );
    assert_eq!(b.allocation_params().len(), 1);
    assert!(b.find_allocation_meta::<video::VideoMeta>().is_some());
    switch.release_request_pad(&inactive);
    let rebound = switch.request_pad_simple("sink_%u").unwrap();
    let c = h.allocation(&rebound);
    assert_ne!(
        b.allocation_pools().next().unwrap().0,
        c.allocation_pools().next().unwrap().0
    );
    assert_eq!(h.router.route.probes.lock().len(), 2);
    let again = h.allocation(&h.input);
    assert_ne!(
        a.allocation_pools().next().unwrap().0,
        again.allocation_pools().next().unwrap().0
    );
    assert_eq!(h.calls.load(Ordering::SeqCst), 4);
}

#[test]
fn queries_before_start_and_after_close_never_reach_encoder() {
    let h = Harness::new();
    let mut query = gst::query::Allocation::new(Some(&h.caps), true);
    assert!(!h.input.query(&mut query));
    h.pipeline.set_state(gst::State::Paused).unwrap();
    h.allocation(&h.input);
    h.router.close();
    assert!(!h.input.query(&mut query));
    assert_eq!(h.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn incompatible_caps_and_changed_edges_are_refused() {
    let h = Harness::new();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let caps: gst::Caps = "video/x-raw,format=I420,width=64,height=64,framerate=30/1"
        .parse()
        .unwrap();
    let mut query = gst::query::Allocation::new(Some(&caps), true);
    assert!(!h.input.query(&mut query));
    let (source, sink) = &h.router.route.contract.edges[0];
    source.unlink(sink).unwrap();
    let mut query = gst::query::Allocation::new(Some(&h.caps), true);
    assert!(!h.input.query(&mut query));
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn pool_only_response_is_not_a_valid_proposal() {
    let h = Harness::new();
    h.pipeline.set_state(gst::State::Paused).unwrap();
    let mut query = h.allocation(&h.input);
    assert!(proposal::valid(&query, &h.router.route.contract));
    query.remove_nth_allocation_param(0);
    assert!(!proposal::valid(&query, &h.router.route.contract));
}
