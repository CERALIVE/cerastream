use super::*;
use gstreamer_app::AppSink;
use gstreamer_video::VideoMeta;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Evidence {
    samples: BTreeMap<String, BTreeSet<&'static str>>,
    counts: BTreeMap<&'static str, usize>,
    errors: Vec<String>,
    proposals: usize,
}

fn observe(pad: &gst::Pad, stage: &'static str, evidence: &Arc<Mutex<Evidence>>) {
    let evidence = Arc::clone(evidence);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, probe| {
        let Some(buffer) = probe.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        let mut evidence = evidence.lock();
        *evidence.counts.entry(stage).or_default() += 1;
        let memory = buffer.peek_memory(0);
        let dmabuf = gst::glib::Type::from_name("GstDmaBufAllocator");
        if !memory
            .allocator()
            .is_some_and(|allocator| dmabuf.is_some_and(|kind| allocator.type_().is_a(kind)))
            && evidence.errors.is_empty()
        {
            evidence.errors.push(format!("{stage}: non-DMA-BUF memory"));
        }
        if let Some(meta) = buffer.meta::<VideoMeta>() {
            let key = format!(
                "memory={:p} size={} offset={} geometry={}x{} strides={:?} planes={:?}",
                memory.as_ptr(),
                memory.size(),
                memory.offset(),
                meta.width(),
                meta.height(),
                meta.stride(),
                meta.offset()
            );
            if evidence.counts[stage] <= 4 {
                println!("BUFFER {stage} pts={:?} {key}", buffer.pts());
            }
            if evidence.samples.len() < 64 || evidence.samples.contains_key(&key) {
                evidence.samples.entry(key).or_default().insert(stage);
            }
        } else if evidence.errors.is_empty() {
            evidence.errors.push(format!("{stage}: missing VideoMeta"));
        }
        gst::PadProbeReturn::Ok
    });
}

fn receive(sink: &AppSink, pipeline: &gst::Pipeline) {
    if sink
        .try_pull_sample(gst::ClockTime::from_seconds(5))
        .is_none()
    {
        let errors: Vec<_> = pipeline
            .bus()
            .unwrap()
            .iter_filtered(&[gst::MessageType::Error])
            .map(|message| format!("{message:?}"))
            .collect();
        panic!("no encoded frame: {errors:?}");
    }
}

struct Running {
    pipeline: gst::Pipeline,
    router: allocation_router::AllocationRouter,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.router.close();
        self.pipeline.set_state(gst::State::Null).unwrap();
    }
}

#[test]
#[ignore = "requires idle RK3588, BOARD_HDMI_DEVICE and BOARD_ALLOCATION_CHARACTERIZATION=1"]
fn hardware_shared_buffers_survive_preview_toggles() {
    run_hardware_pipeline(false);
}

#[test]
#[ignore = "requires idle RK3588, BOARD_HDMI_DEVICE and BOARD_ALLOCATION_CHARACTERIZATION=1"]
fn hardware_switch_to_smpte_remains_productive() {
    run_hardware_pipeline(true);
}

fn run_hardware_pipeline(switch_after_toggles: bool) {
    assert_eq!(
        std::env::var("BOARD_ALLOCATION_CHARACTERIZATION").as_deref(),
        Ok("1")
    );
    let device = std::env::var("BOARD_HDMI_DEVICE").unwrap();
    assert!(std::env::var("GST_MPP_ALLOW_CPU_COPY").is_err());
    gst::init().unwrap();
    let caps =
        "video/x-raw,format=NV12,width=3840,height=2160,framerate=60000/1001,colorimetry=2:4:7:1";
    for codec in ["mpph264enc", "mpph265enc"] {
        let launch = format!(
            "v4l2src name=capture io-mode=dmabuf ! video/x-raw,format=NV16,width=3840,height=2160,framerate=60000/1001,colorimetry=2:4:7:1 ! rgaconvert name=producer_a ! videorate ! {caps} ! queue ! video_switch.sink_0 \
             videotestsrc is-live=true ! rgaconvert name=producer_b ! videorate ! {caps} ! queue ! video_switch.sink_1 \
             fallbackswitch name=video_switch auto-switch=false ! queue ! tee name=preview_tee \
             preview_tee. ! {codec} name=program bitrate=5000000 rc-mode=cbr ! appsink name=output sync=false async=false max-buffers=8 drop=true \
             preview_tee. ! valve name=preview_valve drop=true ! queue leaky=downstream ! rgaconvert name=preview_scale ! video/x-raw,format=NV12,width=640,height=360 ! mpph264enc name=preview_encoder bitrate=500000 rc-mode=cbr ! h264parse ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=preview_output sync=false async=false max-buffers=8 drop=true"
        );
        let pipeline = gst::parse::launch(&launch)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        pipeline
            .by_name("capture")
            .unwrap()
            .set_property("device", &device);
        let program = pipeline.by_name("program").unwrap();
        let router = allocation_router::AllocationRouter::install(
            &pipeline,
            &program,
            &caps.parse().unwrap(),
            (640, 360),
        )
        .unwrap();
        let running = Running { pipeline, router };
        let pipeline = &running.pipeline;
        let evidence = Arc::new(Mutex::new(Evidence::default()));
        for (name, pad, stage) in [
            ("producer_a", "src", "producer"),
            ("producer_b", "src", "inactive"),
            ("video_switch", "src", "switch"),
            ("program", "sink", "program"),
            ("preview_scale", "sink", "preview-input"),
            ("preview_scale", "src", "preview-output"),
            ("preview_encoder", "sink", "preview-encoder"),
        ] {
            observe(
                &pipeline.by_name(name).unwrap().static_pad(pad).unwrap(),
                stage,
                &evidence,
            );
        }
        let observed = Arc::clone(&evidence);
        pipeline
            .by_name("producer_a")
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, probe| {
                if probe.mask.contains(gst::PadProbeType::PULL) {
                    if let Some(query) = probe.query() {
                        if let gst::QueryView::Allocation(query) = query.view() {
                            let mut observed = observed.lock();
                            observed.proposals += 1;
                            if !matches!(query.allocation_pools().next(), Some((Some(_), _, 3, 0)))
                                || query.allocation_params().len() != 1
                            {
                                observed
                                    .errors
                                    .push("videorate lost or altered the MPP proposal".to_string());
                            }
                            println!(
                                "POST_VIDEORATE pools={:?} params={:?}",
                                query.allocation_pools().collect::<Vec<_>>(),
                                query.allocation_params().collect::<Vec<_>>()
                            );
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            });
        let switch = pipeline.by_name("video_switch").unwrap();
        switch.set_property("active-pad", switch.static_pad("sink_0").unwrap());
        let output = pipeline
            .by_name("output")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        let preview = pipeline
            .by_name("preview_output")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        for _ in 0..12 {
            receive(&output, pipeline);
        }
        {
            let observed = evidence.lock();
            println!(
                "CLOSED {codec} counts={:?} errors={:?}",
                observed.counts, observed.errors
            );
        }
        assert!(evidence
            .lock()
            .samples
            .values()
            .any(|stages| ["producer", "switch", "program"]
                .iter()
                .all(|stage| stages.contains(stage))));
        let valve = pipeline.by_name("preview_valve").unwrap();
        for cycle in 0..3 {
            evidence.lock().samples.clear();
            valve.set_property("drop", false);
            for _ in 0..12 {
                receive(&preview, pipeline);
                receive(&output, pipeline);
            }
            let observed = evidence.lock();
            println!(
                "OPEN {codec} cycle={cycle} counts={:?} proposals={} errors={:?}",
                observed.counts, observed.proposals, observed.errors
            );
            for (identity, stages) in &observed.samples {
                println!("IDENTITY {identity} stages={stages:?}");
            }
            assert!(observed.errors.is_empty());
            assert!(observed.samples.values().any(|stages| [
                "producer",
                "switch",
                "program",
                "preview-input"
            ]
            .iter()
            .all(|stage| stages.contains(stage))));
            assert!(observed
                .samples
                .values()
                .any(|stages| ["preview-output", "preview-encoder"]
                    .iter()
                    .all(|stage| stages.contains(stage))));
            drop(observed);
            valve.set_property("drop", true);
            for _ in 0..12 {
                receive(&output, pipeline);
            }
            println!(
                "MEMORY {codec} cycle={cycle} {}",
                std::fs::read_to_string("/proc/self/status")
                    .unwrap()
                    .lines()
                    .filter(|line| line.starts_with("VmRSS:"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            println!(
                "DMA {codec} cycle={cycle} {}",
                std::fs::read_to_string("/sys/kernel/debug/dma_buf/bufinfo")
                    .unwrap()
                    .lines()
                    .filter(|line| line.starts_with("Total "))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        assert!(
            evidence
                .lock()
                .counts
                .get("inactive")
                .copied()
                .unwrap_or_default()
                > 0
        );
        if switch_after_toggles {
            let start = Instant::now();
            switch.set_property("active-pad", switch.static_pad("sink_1").unwrap());
            while start.elapsed() < Duration::from_secs(1) {
                receive(&output, pipeline);
            }
        }
        running.router.close();
        pipeline.set_state(gst::State::Null).unwrap();
        for name in [
            "producer_a",
            "producer_b",
            "preview_scale",
            "program",
            "preview_encoder",
        ] {
            let element = pipeline.by_name(name).unwrap();
            for counter in [
                "conversion-fallback-frames",
                "conversion-dropped-frames",
                "layout-rejections",
            ] {
                let value = element.property::<u64>(counter);
                println!("COUNTER {codec} {name} {counter}={value}");
                assert_eq!(value, 0);
            }
        }
    }
}
