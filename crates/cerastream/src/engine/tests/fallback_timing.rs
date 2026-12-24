use super::*;

#[test]
fn uhd_ball_renders_at_one_third_size_before_rga_at_program_rate() {
    gst::init().unwrap();
    let plan = PlatformPlan::new(cerastream_hal::HardwareKind::Rk3588);
    for (width, height, render_w, render_h) in [(2160, 3840, 720, 1280), (3840, 2160, 1280, 720)] {
        for fps in ["30/1", "50/1", "60000/1001", "60/1"] {
            let caps = |w, h| {
                format!("video/x-raw,format=NV12,width={w},height={h},pixel-aspect-ratio=1/1,framerate={fps},colorimetry=bt709")
            };
            let output = caps(width, height);
            let chain = synthetic_leg_plan(&output, crate::engine::LEG_A.1, plan);
            assert_eq!(chain[0].factory, "videotestsrc");
            assert_eq!(chain[0].prop_value("pattern"), Some("ball"));
            assert_eq!(chain[0].prop_value("is-live"), Some("true"));
            assert_eq!(chain[1].factory, "capsfilter");
            assert_eq!(
                chain[1]
                    .prop_value("caps")
                    .unwrap()
                    .parse::<gst::Caps>()
                    .unwrap(),
                caps(render_w, render_h).parse::<gst::Caps>().unwrap()
            );
            assert_eq!(chain[2].factory, "rgaconvert");
            assert_eq!(chain[3].factory, "videorate");
            assert_eq!(chain[4], ElementSpec::caps(&output));
            assert_eq!(chain[5].factory, "queue");
        }
    }
}

#[test]
fn standby_smpte_and_smaller_ball_keep_direct_converter_input() {
    gst::init().unwrap();
    let plan = PlatformPlan::new(cerastream_hal::HardwareKind::Rk3588);
    for (pattern, w, h) in [
        ("black", 2160, 3840),
        ("smpte", 3840, 2160),
        ("ball", 1080, 1920),
    ] {
        let output = format!("video/x-raw,format=NV12,width={w},height={h},framerate=60/1");
        let chain = synthetic_leg_plan(&output, pattern, plan);
        assert_eq!(chain[1].factory, "rgaconvert");
        assert_eq!(chain[3], ElementSpec::caps(&output));
    }
}

struct Fixture {
    pipeline: gst::Pipeline,
    switch: gst::Element,
    fallback: gst::Pad,
    output: gst_app::AppSink,
    raw_output: Arc<AtomicU64>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.pipeline.set_state(gst::State::Null).unwrap();
    }
}

impl Fixture {
    fn new(pattern: &str) -> Self {
        gst::init().unwrap();
        let caps = "video/x-raw,format=I420,width=320,height=240,framerate=60/1";
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc name=primary is-live=true pattern=ball ! videorate name=primary_rate ! {caps} ! queue ! sw.sink_0 \
             fallbackswitch name=sw auto-switch=false timeout=1000000000 ! queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! \
             appsink name=output sync=false async=false max-buffers=1 drop=true"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let switch = pipeline.by_name("sw").unwrap();
        let (fallback, _) = build_leg(
            &pipeline,
            &switch,
            &caps.parse().unwrap(),
            1,
            pattern,
            PlatformPlan::new(cerastream_hal::HardwareKind::Generic),
        )
        .unwrap();
        switch.set_property("active-pad", switch.static_pad("sink_0").unwrap());
        let output = pipeline
            .by_name("output")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let raw_output = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&raw_output);
        switch
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                observed.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        Self {
            pipeline,
            switch,
            fallback,
            output,
            raw_output,
        }
    }

    fn receive(&self) -> gst::Sample {
        self.output
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .unwrap_or_else(|| {
                let errors: Vec<_> = self
                    .pipeline
                    .bus()
                    .unwrap()
                    .iter_filtered(&[gst::MessageType::Error])
                    .collect();
                panic!("no encoded frame: {errors:?}")
            })
    }

    fn slow_source(&self) {
        let source = self
            .pipeline
            .iterate_sources()
            .into_iter()
            .map(Result::unwrap)
            .find(|element| element.name() != "primary")
            .unwrap();
        source
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, _| {
                // Deliberate workload injection, not a synchronization sleep.
                std::thread::sleep(Duration::from_millis(25));
                gst::PadProbeReturn::Ok
            });
    }

    fn select_and_receive(&self, pad: &gst::Pad) {
        let before = self.raw_output.load(Ordering::Relaxed);
        self.switch.set_property("active-pad", pad);
        let mut previous = self.receive().buffer().unwrap().pts().unwrap();
        for _ in 0..30 {
            let sample = self.receive();
            let pts = sample.buffer().unwrap().pts().unwrap();
            assert!(
                pts > previous,
                "encoded PTS failed to advance: {previous} -> {pts}"
            );
            previous = pts;
        }
        assert!(self.raw_output.load(Ordering::Relaxed) >= before + 30);
    }
}

#[test]
fn smpte_remains_productive_when_generation_is_slower_than_nominal_rate() {
    // Given a live primary and the production fallback builder, with the
    // fallback renderer taking longer than the nominal 16.7 ms frame period.
    let fixture = Fixture::new("smpte");
    fixture.slow_source();
    fixture.pipeline.set_state(gst::State::Playing).unwrap();
    for _ in 0..120 {
        fixture.receive();
    }

    // When the live graph selects its already-running fallback.
    // Then raw and encoded output advance beyond the old primary's queued AU.
    fixture.select_and_receive(&fixture.fallback);
}

#[test]
fn ball_remains_productive_when_generation_is_slower_than_nominal_rate() {
    // Given the other production fallback pattern under the same slow workload.
    let fixture = Fixture::new("ball");
    fixture.slow_source();
    fixture.pipeline.set_state(gst::State::Playing).unwrap();
    for _ in 0..120 {
        fixture.receive();
    }

    // When selected, then raw and encoded output keep advancing.
    fixture.select_and_receive(&fixture.fallback);
}

#[test]
fn healthy_synthetic_legs_keep_encoding_across_round_trip_switches() {
    // Given two unconstrained live synthetic producers.
    let fixture = Fixture::new("smpte");
    fixture.pipeline.set_state(gst::State::Playing).unwrap();
    for _ in 0..30 {
        fixture.receive();
    }

    // When repeatedly switching, then both sources continue through the encoder.
    for _ in 0..3 {
        fixture.select_and_receive(&fixture.fallback);
        fixture.select_and_receive(&fixture.switch.static_pad("sink_0").unwrap());
    }
}

#[test]
fn synthetic_timestamp_update_preserves_shared_pixel_memory() {
    // Given a retained reference to the buffer before the production timing probe.
    let fixture = Fixture::new("smpte");
    fixture.slow_source();
    let rate = fixture
        .pipeline
        .iterate_elements()
        .into_iter()
        .map(Result::unwrap)
        .find(|element| {
            element.name() != "primary_rate"
                && element
                    .factory()
                    .is_some_and(|factory| factory.name() == "videorate")
        })
        .unwrap();
    let sink = rate.static_pad("sink").unwrap();
    let original = Arc::new(Mutex::new(None::<gst::Buffer>));
    let before = Arc::clone(&original);
    sink.peer()
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, probe| {
            *before.lock() = probe.buffer().cloned();
            gst::PadProbeReturn::Ok
        });
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    sink.add_probe(gst::PadProbeType::BUFFER, move |_, probe| {
        let retained = original.lock().take();
        if let (Some(original), Some(updated)) = (retained, probe.buffer()) {
            let _ = tx.try_send((original, updated.clone()));
        }
        gst::PadProbeReturn::Ok
    });

    // When a generated frame crosses the production timing probe.
    fixture.pipeline.set_state(gst::State::Playing).unwrap();
    let (original, updated) = rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Then only its timestamp/header changes, not its shared pixel allocation.
    assert_ne!(original.pts(), updated.pts());
    assert_eq!(original.n_memory(), updated.n_memory());
    for index in 0..original.n_memory() {
        assert_eq!(
            original.peek_memory(index).as_ptr(),
            updated.peek_memory(index).as_ptr()
        );
    }
    assert_eq!(original.duration(), updated.duration());
    assert_eq!(original.flags(), updated.flags());
    assert_eq!(updated.dts(), None);
}
