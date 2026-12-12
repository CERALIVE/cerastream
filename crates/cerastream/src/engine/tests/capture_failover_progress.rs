use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cerastream_ipc::events::CaptureState;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSink;

use super::Matrix;

impl Matrix {
    pub(super) fn checkpoint(&mut self, state: CaptureState, active: &str, degraded: &[&str]) {
        let (observed, input, mut lost, produced, session_id) = {
            let inner = self.engine.inner.lock();
            let session = inner.session.as_ref().expect("session stays streaming");
            let capture = session.active_encode().capture.expect("capture status");
            (
                capture.state,
                session.active.clone(),
                capture
                    .degraded_inputs
                    .iter()
                    .map(|item| item.input_id.clone())
                    .collect::<Vec<_>>(),
                Arc::clone(&session.produced),
                session.session_id.clone(),
            )
        };
        if self.last_session_id != session_id {
            self.last_session_id = session_id;
            self.last_produced = 0;
        }
        let deadline = Instant::now() + Duration::from_millis(750);
        while produced.load(Ordering::Acquire) <= self.last_produced && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let now = produced.load(Ordering::Acquire);
        assert!(
            now > self.last_produced,
            "checkpoint {}: program froze at {active}: {now} <= {}{}",
            self.states.len(),
            self.last_produced,
            self.loss_trace
                .as_ref()
                .map_or_else(String::new, |trace| trace.failure(&input))
        );
        self.last_produced = now;
        lost.sort();
        let mut expected: Vec<_> = degraded.iter().map(|id| (*id).to_string()).collect();
        expected.sort();
        assert_eq!(observed, state);
        assert_eq!(input, active);
        assert_eq!(lost, expected);
        assert!(
            self.engine.watchdog_healthy(),
            "watchdog unhealthy on {active}"
        );
        self.states.push(observed);
        self.assert_no_config_change();
    }

    pub(super) fn watch_loss(&mut self) {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().expect("live failover graph");
        let pipeline = session.pipeline.clone();
        let switch = session.switch.clone().expect("video switch");
        let sink = pipeline
            .by_name("appsink")
            .expect("program sink")
            .downcast::<AppSink>()
            .expect("program appsink");
        let mux = pipeline.by_name("mux").expect("program mux");
        let mut trace = LossTrace {
            start: Instant::now(),
            pipeline,
            switch,
            sink,
            events: Arc::default(),
            probes: Vec::new(),
        };
        for leg in &session.legs {
            trace.watch(&leg.sink_pad, format!("switch input {}", leg.id));
        }
        let switch_output = trace.switch.static_pad("src").expect("video switch output");
        trace.watch(&switch_output, "switch output".into());
        for pad in mux.sink_pads() {
            trace.watch(&pad, format!("mux input {}", pad.name()));
        }
        let program = trace.sink.static_pad("sink").expect("program sink pad");
        trace.watch(&program, "program sink".into());
        self.loss_trace = Some(trace);
    }

    pub(super) fn mark_loss(&self, label: &str) {
        let trace = self.loss_trace.as_ref().expect("loss observer");
        trace.record(trace.snapshot(label));
    }
}

pub(super) struct LossTrace {
    start: Instant,
    pipeline: gst::Pipeline,
    switch: gst::Element,
    sink: AppSink,
    events: Arc<Mutex<Vec<(Duration, String)>>>,
    probes: Vec<(gst::Pad, gst::PadProbeId)>,
}

impl LossTrace {
    fn watch(&mut self, pad: &gst::Pad, label: String) {
        let events = Arc::clone(&self.events);
        let start = self.start;
        let path = pad.path_string();
        let id = pad
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                if let Some(gst::PadProbeData::Event(event)) = &info.data {
                    if event.type_() == gst::EventType::Eos {
                        events.lock().expect("failover timeline").push((
                            start.elapsed(),
                            format!("EOS {label} {path} {:?}", event.seqnum()),
                        ));
                    }
                }
                gst::PadProbeReturn::Ok
            })
            .expect("EOS observation probe");
        self.probes.push((pad.clone(), id));
    }

    fn snapshot(&self, label: &str) -> String {
        let selected = self.switch.property::<Option<gst::Pad>>("active-pad");
        let pad = selected.as_ref().map(|pad| pad.name());
        let peer = selected.and_then(|pad| pad.peer().map(|peer| peer.path_string()));
        format!(
            "{label}: pipeline={} active-pad={pad:?} peer={peer:?} appsink.is_eos={}",
            self.pipeline.current_state(),
            self.sink.is_eos()
        )
    }

    fn record(&self, entry: String) {
        self.events
            .lock()
            .expect("failover timeline")
            .push((self.start.elapsed(), entry));
    }

    fn failure(&self, active: &str) -> String {
        // Snapshot before Matrix::drop sets NULL. AppSink then reports EOS
        // even if no downstream EOS event was ever received.
        self.record(self.snapshot("checkpoint expired"));
        let mut timeline = self.events.lock().expect("failover timeline").clone();
        timeline.sort_by_key(|(at, _)| *at);
        let error = self
            .pipeline
            .bus()
            .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]));
        format!(
            "\nlogical active={active}; failover timeline={timeline:?}; first bus error={error:?}"
        )
    }
}

impl Drop for LossTrace {
    fn drop(&mut self) {
        for (pad, id) in self.probes.drain(..) {
            pad.remove_probe(id);
        }
    }
}
