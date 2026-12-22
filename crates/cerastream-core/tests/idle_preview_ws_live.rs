//! Local end-to-end gst proof of the on-demand idle preview (Todo 10): a real
//! `PreviewServer` fronts a real standalone `IdlePreviewPipeline` (videotestsrc as
//! the applied source), and a real WebSocket client verifies the full cycle —
//!
//!   * **connect** → real keyframe-bearing H.264 access units flow while the engine
//!     is idle (no program stream at all here — only the idle capture→encode leg);
//!   * **disconnect** → the idle pipeline reaches NULL within the teardown debounce
//!     (device released), the invariant the capture-lease handoff relies on;
//!   * **reconnect** → a fresh idle pipeline re-arms and access units flow again.
//!
//! This is the integration counterpart to the pure director transition tests in
//! `cerastream/src/engine.rs` and the pipeline-only proof in `idle_preview_live.rs`.

#![cfg(all(feature = "gst", feature = "preview"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cerastream_core::graph::spec::{ElementSpec, GraphSpec, Link};
use cerastream_core::graph::{Framerate, Resolution};
use cerastream_core::preview::{
    build_idle_preview_spec, AccessUnit, IdlePreviewPipeline, IdlePreviewSpec, LegControl,
    PreviewActivation, PreviewEvent, PreviewServer, PreviewSourceFailure, PreviewTimings,
};
use cerastream_core::sources::{InputKind, SourceSpec};
use cerastream_testkit::skip;
use futures_util::{SinkExt, StreamExt};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

/// A real [`LegControl`] that builds a standalone videotestsrc idle pipeline on
/// activate and tears it to NULL (bounded) on deactivate — the product idle leg
/// with the applied device swapped for a hermetic test source.
struct RealIdleLeg {
    publisher: OnceLock<broadcast::Sender<PreviewEvent>>,
    pipeline: Mutex<Option<IdlePreviewPipeline>>,
    reached_null: Arc<AtomicBool>,
    pipelines: Mutex<Vec<gst::glib::WeakRef<gst::Pipeline>>>,
}

impl RealIdleLeg {
    fn new() -> Self {
        Self {
            publisher: OnceLock::new(),
            pipeline: Mutex::new(None),
            reached_null: Arc::new(AtomicBool::new(false)),
            pipelines: Mutex::new(Vec::new()),
        }
    }

    /// Wire the server's bus publisher after the server is built (the leg publishes
    /// onto the same channel the server fans out from).
    fn set_publisher(&self, publisher: broadcast::Sender<PreviewEvent>) {
        let _ = self.publisher.set(publisher);
    }
}

impl LegControl for RealIdleLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        let Some(publisher) = self.publisher.get() else {
            return PreviewActivation::Failed(PreviewSourceFailure::PipelineFailed);
        };
        let mut slot = self.pipeline.lock();
        if slot.is_some() {
            return PreviewActivation::Active;
        }
        self.reached_null.store(false, Ordering::SeqCst);
        match build_idle(publisher) {
            Some(pipeline) => {
                self.pipelines.lock().push(pipeline.pipeline().downgrade());
                *slot = Some(pipeline);
                PreviewActivation::Active
            }
            None => PreviewActivation::Failed(PreviewSourceFailure::PipelineFailed),
        }
    }

    fn deactivate(&self) {
        let pipeline = self.pipeline.lock().take();
        if let Some(pipeline) = pipeline {
            let nulled = pipeline.stop_bounded(Duration::from_secs(3));
            drop(pipeline);
            self.reached_null.store(nulled, Ordering::SeqCst);
        }
    }
}

/// Build a real idle preview pipeline off videotestsrc, attach its appsink to the
/// preview publisher, and start it. `None` when a required element is missing.
fn build_idle(publisher: &broadcast::Sender<PreviewEvent>) -> Option<IdlePreviewPipeline> {
    let source = SourceSpec::build(InputKind::TestPattern {
        resolution: Resolution::P720,
        framerate: Framerate::F30,
    });
    let spec = prune_to_appsink(&build_idle_preview_spec(
        &source,
        None,
        &IdlePreviewSpec::default(),
    ));
    let pipeline = IdlePreviewPipeline::realize(&spec).ok()?;
    let sink = pipeline.sink()?;
    attach_publisher(&sink, publisher.clone());
    pipeline.play().ok()?;
    Some(pipeline)
}

/// Wire the appsink's encoded H.264 buffers onto the preview bus — the same bridge
/// `cerastream/src/engine.rs` installs for the product idle pipeline.
fn attach_publisher(sink: &gst_app::AppSink, publisher: broadcast::Sender<PreviewEvent>) {
    sink.set_property("emit-signals", false);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer() {
                    let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let pts_us = buffer
                        .pts()
                        .map(|t| i64::try_from(t.useconds()).unwrap_or(i64::MAX))
                        .unwrap_or(0);
                    if let Ok(map) = buffer.map_readable() {
                        let _ = publisher.send(PreviewEvent::Au(AccessUnit::new(
                            keyframe,
                            pts_us,
                            map.as_slice().to_vec(),
                        )));
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// Keep only the elements reachable backward from the terminal appsink, then
/// re-index. A `videotestsrc` `SourceSpec` carries a muted audio-tone leg a real
/// capture device never has and the idle preview does not consume; pruning it lets
/// the exact video encode chain realize hermetically.
fn prune_to_appsink(spec: &GraphSpec) -> GraphSpec {
    let sink = spec
        .elements
        .iter()
        .position(|e| e.factory == "appsink")
        .expect("idle spec has an appsink");
    let mut keep = vec![false; spec.elements.len()];
    let mut stack = vec![sink];
    keep[sink] = true;
    while let Some(node) = stack.pop() {
        for l in &spec.links {
            if l.to == node && !keep[l.from] {
                keep[l.from] = true;
                stack.push(l.from);
            }
        }
    }
    let mut remap = vec![usize::MAX; spec.elements.len()];
    let mut pruned = GraphSpec::new();
    for (i, e) in spec.elements.iter().enumerate() {
        if keep[i] {
            let mut out = ElementSpec::new(&e.factory);
            out.name = e.name.clone();
            out.role = e.role;
            out.props = e.props.clone();
            remap[i] = pruned.push(out);
        }
    }
    for l in &spec.links {
        if keep[l.from] && keep[l.to] {
            pruned.links.push(Link {
                from: remap[l.from],
                from_pad: l.from_pad.clone(),
                to: remap[l.to],
                to_pad: l.to_pad.clone(),
            });
        }
    }
    pruned
}

fn required_elements_present() -> bool {
    gst::init().is_ok()
        && ["videotestsrc", "x264enc", "h264parse", "appsink"]
            .iter()
            .all(|f| gst::ElementFactory::find(f).is_some())
}

/// Connect a WebCodecs client naming its applied `input_id`, and pull until a
/// codec-config text frame and a keyframe-bearing binary access unit are observed
/// (real H.264), or the deadline elapses. Returns whether both were seen.
async fn observe_h264(addr: std::net::SocketAddr, input_id: &str) -> bool {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("connect");
    let (mut write, mut read) = ws.split();
    write
        .send(Message::text(format!(
            r#"{{"action":"start","tier":"webcodecs","input_id":"{input_id}"}}"#
        )))
        .await
        .expect("send start");

    let mut config_seen = false;
    let mut keyframe_seen = false;
    let mut access_units = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline
        && !(config_seen && keyframe_seen && access_units >= 30)
    {
        match tokio::time::timeout(Duration::from_secs(2), read.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let v: serde_json::Value = serde_json::from_str(&text).expect("json");
                if v["type"] == "codec-config" {
                    config_seen = true;
                }
            }
            Ok(Some(Ok(Message::Binary(bytes)))) => {
                access_units += 1;
                assert!(config_seen, "codec-config precedes any access unit");
                // The first AU to a fresh consumer is keyframe-first (flag bit 0).
                if bytes.first().is_some_and(|b| b & 0x01 == 0x01) {
                    keyframe_seen = true;
                }
            }
            Ok(Some(Ok(_))) => {}
            _ => break,
        }
    }
    let _ = write.send(Message::Close(None)).await;
    config_seen && keyframe_seen && access_units >= 30
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_preview_ws_connect_flow_disconnect_reconnect() {
    if !required_elements_present() {
        skip!("idle_preview_ws_live: gstreamer init or a required element is missing");
        return;
    }

    let leg = Arc::new(RealIdleLeg::new());
    let reached_null = Arc::clone(&leg.reached_null);
    let server = Arc::new(PreviewServer::with_leg(640, 360, leg.clone()).with_timings(
        PreviewTimings {
            ping_interval: Duration::from_millis(500),
            pong_deadline: Duration::from_secs(30),
            teardown_debounce: Duration::from_millis(50),
            init_deadline: Duration::from_secs(5),
        },
    ));
    // Wire the leg onto the server's bus now that the server exists.
    leg.set_publisher(server.publisher());

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let serving = tokio::spawn(Arc::clone(&server).serve(listener));

    // Given one idle server, each consumer cycle builds and releases a fresh graph.
    for cycle in 1..=20 {
        // When a client receives real media and disconnects, the debounce tears down.
        assert!(
            observe_h264(addr, "videotestsrc").await,
            "cycle {cycle}: media"
        );
        let mut nulled = false;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if reached_null.load(Ordering::SeqCst) {
                nulled = true;
                break;
            }
        }
        assert!(nulled, "cycle {cycle}: bounded cleanup");
        // Then every observed pipeline has finalized, not merely reached NULL.
        let pipelines = leg.pipelines.lock();
        assert_eq!(pipelines.len(), cycle, "one fresh pipeline per consumer");
        let retained = pipelines.iter().filter(|p| p.upgrade().is_some()).count();
        eprintln!(
            "ws_cycle={cycle} observed={} retained={retained} access_units>=30",
            pipelines.len()
        );
        assert_eq!(retained, 0, "cycle {cycle}: idle graph retained after Drop");
    }
    serving.abort();
    assert!(serving.await.expect_err("server cancelled").is_cancelled());
}
