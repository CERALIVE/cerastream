//! Query-only board characterization. No source, buffer production or router.

use gstreamer as gst;
use gstreamer_video::prelude::*;

#[derive(Clone, Copy, Debug)]
enum Fanout {
    Direct,
    ProgramOnly,
    WithPreview,
}

struct Fixture {
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    switch: gst::Element,
    inputs: [gst::Pad; 2],
}

impl Fixture {
    fn new(codec: &str, fanout: Fanout) -> Self {
        let pipeline = gst::Pipeline::new();
        let encoder = gst::ElementFactory::make(codec).build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        let switch = gst::ElementFactory::make("fallbackswitch")
            .property("auto-switch", false)
            .build()
            .unwrap();
        let queue = gst::ElementFactory::make("queue").build().unwrap();
        pipeline
            .add_many([&switch, &queue, &encoder, &sink])
            .unwrap();
        switch.link(&queue).unwrap();
        encoder.link(&sink).unwrap();
        match fanout {
            Fanout::Direct => queue.link(&encoder).unwrap(),
            Fanout::ProgramOnly | Fanout::WithPreview => {
                let tee = gst::ElementFactory::make("tee").build().unwrap();
                pipeline.add(&tee).unwrap();
                queue.link(&tee).unwrap();
                tee.link(&encoder).unwrap();
                match fanout {
                    Fanout::WithPreview => {
                        let valve = gst::ElementFactory::make("valve")
                            .property("drop", true)
                            .build()
                            .unwrap();
                        let queue = gst::ElementFactory::make("queue")
                            .property_from_str("leaky", "downstream")
                            .build()
                            .unwrap();
                        let convert = gst::ElementFactory::make("rgaconvert").build().unwrap();
                        let caps: gst::Caps = "video/x-raw,format=NV12,width=640,height=360"
                            .parse()
                            .unwrap();
                        let filter = gst::ElementFactory::make("capsfilter")
                            .property("caps", &caps)
                            .build()
                            .unwrap();
                        let preview_encoder =
                            gst::ElementFactory::make("mpph264enc").build().unwrap();
                        let parser = gst::ElementFactory::make("h264parse").build().unwrap();
                        let sink = gst::ElementFactory::make("appsink")
                            .property("sync", false)
                            .property("async", false)
                            .build()
                            .unwrap();
                        let chain = [
                            &valve,
                            &queue,
                            &convert,
                            &filter,
                            &preview_encoder,
                            &parser,
                            &sink,
                        ];
                        pipeline.add_many(chain).unwrap();
                        gst::Element::link_many(chain).unwrap();
                        tee.link(&valve).unwrap();
                    }
                    Fanout::Direct | Fanout::ProgramOnly => {}
                }
            }
        }
        let inputs = std::array::from_fn(|_| switch.request_pad_simple("sink_%u").unwrap());
        let fixture = Self {
            pipeline,
            encoder,
            switch,
            inputs,
        };
        fixture.pipeline.set_state(gst::State::Paused).unwrap();
        fixture
            .pipeline
            .state(gst::ClockTime::from_seconds(3))
            .0
            .unwrap();
        fixture
            .switch
            .set_property("active-pad", &fixture.inputs[0]);
        assert_eq!(
            fixture.switch.property::<Option<gst::Pad>>("active-pad"),
            Some(fixture.inputs[0].clone())
        );
        fixture
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.pipeline.set_state(gst::State::Null).unwrap();
        for pad in &self.inputs {
            self.switch.release_request_pad(pad);
        }
    }
}

fn query(pad: &gst::Pad, caps: &gst::Caps) -> (bool, gst::query::Allocation<gst::Query>) {
    let mut allocation = gst::query::Allocation::new(Some(caps), true);
    let accepted = pad.query(&mut allocation);
    (accepted, allocation)
}

fn describe(label: &str, result: &(bool, gst::query::Allocation<gst::Query>)) {
    let (accepted, query) = result;
    println!(
        "CASE {label}: accepted={accepted} caps={:?} need_pool={}",
        query.caps(),
        query.need_pool()
    );
    for (pool, size, min, max) in query.allocation_pools() {
        println!("POOL identity={pool:?} size={size} min={min} max={max}");
        if let Some(pool) = pool {
            let config = pool.config();
            println!("POOL_CONFIG {config:?}");
            println!(
                "POOL_ALLOCATOR {:?} ALIGNMENT {:?} OPTIONS {:?}",
                config.allocator(),
                config.video_alignment(),
                config.options().collect::<Vec<_>>()
            );
        }
    }
    for params in query.allocation_params() {
        println!("QUERY_ALLOCATOR {params:?}");
    }
    for meta in query.allocation_metas() {
        println!("QUERY_META {meta:?}");
    }
}

#[test]
#[ignore = "requires an idle RK3588 board and BOARD_ALLOCATION_CHARACTERIZATION=1"]
fn characterize_stock_switch_and_tee_allocation() {
    assert_eq!(
        std::env::var("BOARD_ALLOCATION_CHARACTERIZATION").as_deref(),
        Ok("1")
    );
    gst::init().unwrap();
    println!("RUNTIME {}", gst::version_string());
    for codec in ["mpph264enc", "mpph265enc"] {
        for geometry in ["width=1920,height=1080", "width=3840,height=2160"] {
            let caps: gst::Caps = format!("video/x-raw,format=NV12,{geometry},framerate=60000/1001,interlace-mode=progressive,colorimetry=bt709").parse().unwrap();
            for fanout in [Fanout::Direct, Fanout::ProgramOnly, Fanout::WithPreview] {
                println!("GRAPH codec={codec} geometry={geometry} fanout={fanout:?}");
                let fixture = Fixture::new(codec, fanout);
                let encoder_sink = fixture.encoder.static_pad("sink").unwrap();
                // Keep every response alive: pointer recycling must not masquerade as pool reuse.
                let direct = query(&encoder_sink, &caps);
                let direct_again = query(&encoder_sink, &caps);
                let active = query(&fixture.inputs[0], &caps);
                let inactive = query(&fixture.inputs[1], &caps);
                for (label, result) in [
                    ("direct", &direct),
                    ("direct-again", &direct_again),
                    ("active-switch", &active),
                    ("inactive-switch", &inactive),
                ] {
                    describe(label, result);
                }
                assert!(
                    direct.0,
                    "direct encoder must answer before routing conclusions are valid"
                );
                assert_eq!(direct.1.caps(), Some(caps.as_ref()));
                let first = direct.1.allocation_pools().next().unwrap().0.unwrap();
                let second = direct_again.1.allocation_pools().next().unwrap().0.unwrap();
                assert_ne!(
                    first, second,
                    "each direct proposal must own a distinct pool"
                );
            }
        }
    }
}
