use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;

pub struct Answerer {
    pipeline: gst::Pipeline,
    webrtcbin: gst::Element,
    tx: mpsc::Sender<AnswererSig>,
    pub rx: mpsc::Receiver<AnswererSig>,
    pub received: Arc<AtomicUsize>,
}

pub enum AnswererSig {
    Answer(String),
    LocalIce(u32, String),
}

impl Answerer {
    pub fn new() -> Self {
        let pipeline = gst::Pipeline::new();
        let webrtcbin = gst::ElementFactory::make("webrtcbin")
            .name("answerer")
            .property_from_str("bundle-policy", "max-bundle")
            .build()
            .unwrap();
        pipeline.add(&webrtcbin).unwrap();
        let (tx, rx) = mpsc::channel();
        let ice_tx = tx.clone();
        webrtcbin.connect("on-ice-candidate", false, move |values| {
            let mline = values[1].get::<u32>().unwrap();
            let candidate = values[2].get::<String>().unwrap();
            if !candidate.is_empty() {
                let _ = ice_tx.send(AnswererSig::LocalIce(mline, candidate));
            }
            None
        });
        let pipeline_weak = pipeline.downgrade();
        let received = Arc::new(AtomicUsize::new(0));
        let packets = Arc::clone(&received);
        webrtcbin.connect_pad_added(move |_bin, pad| {
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            let Some(pipeline) = pipeline_weak.upgrade() else {
                return;
            };
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("signal-handoffs", true)
                .build()
                .unwrap();
            let packets = Arc::clone(&packets);
            sink.connect("handoff", false, move |_| {
                packets.fetch_add(1, Ordering::Relaxed);
                None
            });
            pipeline.add(&sink).unwrap();
            sink.sync_state_with_parent().unwrap();
            pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        });
        pipeline.set_state(gst::State::Playing).unwrap();
        Self {
            pipeline,
            webrtcbin,
            tx,
            rx,
            received,
        }
    }

    pub fn accept_offer_and_answer(&self, offer_sdp: &str) {
        let msg = gst_sdp::SDPMessage::parse_buffer(offer_sdp.as_bytes()).unwrap();
        let offer =
            gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, msg);
        self.webrtcbin
            .emit_by_name::<()>("set-remote-description", &[&offer, &None::<gst::Promise>]);
        let bin = self.webrtcbin.downgrade();
        let tx = self.tx.clone();
        let promise = gst::Promise::with_change_func(move |reply| {
            let Some(answer) = (match reply {
                Ok(Some(reply)) => reply
                    .value("answer")
                    .ok()
                    .and_then(|v| v.get::<gst_webrtc::WebRTCSessionDescription>().ok()),
                _ => None,
            }) else {
                return;
            };
            let Some(bin) = bin.upgrade() else {
                return;
            };
            bin.emit_by_name::<()>("set-local-description", &[&answer, &None::<gst::Promise>]);
            let _ = tx.send(AnswererSig::Answer(answer.sdp().as_text().unwrap()));
        });
        self.webrtcbin
            .emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &promise]);
    }

    pub fn add_remote_ice(&self, mline: u32, candidate: &str) {
        self.webrtcbin
            .emit_by_name::<()>("add-ice-candidate", &[&mline, &candidate]);
    }
}

impl Drop for Answerer {
    fn drop(&mut self) {
        self.pipeline.set_state(gst::State::Null).unwrap();
    }
}
