//! Headless remux integration: drive a REAL MPEG-TS stream through `Rtmp::mock()` and
//! confirm the `tsdemux → h264parse → flvmux → fakesink` graph accepts every buffer
//! without erroring. Network-free (the real RTMP egress is covered by the e2e evidence
//! flow); self-contained (the TS is generated in-process by GStreamer).
//!
//! Skips gracefully when the encode elements needed to synthesize the TS are unavailable,
//! so the default `cargo test` gate stays green on hosts without gst-plugins — the
//! authoritative element-availability check is `tests/check-gst-plugins.sh`.

use cerastream_transport::{Rtmp, Transport, TransportConfig};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

fn have(elements: &[&str]) -> bool {
    gst::init().is_ok()
        && elements
            .iter()
            .all(|e| gst::ElementFactory::find(e).is_some())
}

/// Produce ~2 s of H.264 MPEG-TS by pulling an appsink dry: `videotestsrc → x264enc →
/// h264parse → mpegtsmux → appsink`. Returns the concatenated TS bytes.
fn synth_ts() -> Vec<u8> {
    let pipeline = gst::parse::launch(
        "videotestsrc num-buffers=60 ! video/x-raw,width=320,height=240,framerate=30/1 \
         ! x264enc tune=zerolatency key-int-max=30 speed-preset=ultrafast \
         ! h264parse ! mpegtsmux ! appsink name=sink",
    )
    .expect("synth TS pipeline parses")
    .downcast::<gst::Pipeline>()
    .expect("is a pipeline");

    let sink = pipeline
        .by_name("sink")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();

    let mut ts = Vec::new();
    while let Ok(sample) = sink.pull_sample() {
        if let Some(buf) = sample.buffer() {
            let map = buf.map_readable().unwrap();
            ts.extend_from_slice(map.as_slice());
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    ts
}

#[test]
fn real_ts_remuxes_through_the_mock_rtmp_graph() {
    if !have(&[
        "videotestsrc",
        "x264enc",
        "h264parse",
        "mpegtsmux",
        "appsink",
        "tsdemux",
        "flvmux",
        "fakesink",
    ]) {
        eprintln!("skipping: required gst elements unavailable (see check-gst-plugins.sh)");
        return;
    }

    let ts = synth_ts();
    assert!(ts.len() > 188, "expected a non-trivial TS stream");

    let tx = Rtmp::mock();
    tx.start(&TransportConfig::loopback(0))
        .expect("mock rtmp graph starts");

    let mut accepted = 0usize;
    for chunk in ts.chunks(1316) {
        accepted += tx.send(chunk).expect("remux graph accepts each TS chunk");
    }
    assert_eq!(accepted, ts.len(), "every TS byte was accepted");

    tx.stop();
}
