//! The real preview WebSocket when `webrtcbin` rejects the offer as its local
//! description or never answers that apply. Its own binary: the tracer below
//! answers every server-built `webrtcbin` in the process.
#![cfg(feature = "webrtc")]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use cerastream_core::preview::{
    AccessUnit, PreviewEvent, PreviewServer, StunConfig, QUARANTINE_LIMIT,
};
use futures_util::{SinkExt, StreamExt};
use gst::{glib, prelude::*, subclass::prelude::*};
use gstreamer as gst;
use tokio::sync::mpsc;
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Answer {
    #[default]
    Pass,
    Reject,
    Hold,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ApplyFault {
        pub answer: parking_lot::Mutex<Answer>,
        pub held: parking_lot::Mutex<Option<mpsc::UnboundedSender<gst::Promise>>>,
        pub bins: parking_lot::Mutex<Vec<glib::WeakRef<gst::Element>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ApplyFault {
        const NAME: &'static str = "CerastreamWebrtcApplyFault";
        type Type = super::ApplyFault;
        type ParentType = gst::Tracer;
    }

    impl ObjectImpl for ApplyFault {
        fn constructed(&self) {
            self.parent_constructed();
            self.register_hook(TracerHook::BinAddPost);
        }
    }

    impl GstObjectImpl for ApplyFault {}

    impl TracerImpl for ApplyFault {
        fn bin_add_post(&self, _ts: u64, bin: &gst::Bin, element: &gst::Element, success: bool) {
            if !(success
                && bin.is::<gst::Pipeline>()
                && bin.name() == "webrtc_preview"
                && element.name() == "webrtc_bin")
            {
                return;
            }
            self.bins.lock().push(element.downgrade());
            let fault = self.obj().downgrade();
            element.connect("set-local-description", false, move |values| {
                let fault = fault.upgrade()?;
                let bin = values[0].get::<gst::Element>().unwrap();
                let promise = values[2].get::<gst::Promise>().unwrap();
                let answer = *fault.imp().answer.lock();
                match answer {
                    Answer::Pass => {}
                    Answer::Reject => {
                        bin.stop_signal_emission_by_name("set-local-description");
                        promise.reply(Some(rejection()));
                    }
                    Answer::Hold => {
                        bin.stop_signal_emission_by_name("set-local-description");
                        let held = fault.imp().held.lock();
                        let _ = held.as_ref().unwrap().send(promise);
                    }
                }
                None
            });
        }
    }
}

glib::wrapper! {
    pub struct ApplyFault(ObjectSubclass<imp::ApplyFault>) @extends gst::Tracer, gst::Object;
}

fn rejection() -> gst::Structure {
    let error = glib::Error::new(gst::CoreError::Failed, "local description rejected");
    gst::Structure::builder("application/x-gst-promise")
        .field("error", error)
        .build()
}

fn keyframe() -> Vec<u8> {
    let mut au = Vec::new();
    for nal in [
        &[0x67u8, 0x64, 0x00, 0x28, 0xac, 0xd9][..],
        &[0x68u8, 0xee, 0x3c, 0x80][..],
        &[0x65u8, 0x88, 0x84, 0x00, 0x10][..],
    ] {
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(nal);
    }
    au
}

async fn start(addr: SocketAddr) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .unwrap();
    ws.send(Message::text(r#"{"action":"start","tier":"webrtc"}"#))
        .await
        .unwrap();
    ws
}

/// Every text frame until the server ends the session. The deadline sits well
/// above teardown's one-second apply-settle wait, so an unbounded wait fails here.
async fn frames_until_end(ws: &mut Ws) -> Vec<serde_json::Value> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut frames = Vec::new();
        while let Some(Ok(frame)) = ws.next().await {
            match frame {
                Message::Text(text) => frames.push(serde_json::from_str(&text).unwrap()),
                Message::Close(_) => break,
                _ => {}
            }
        }
        frames
    })
    .await
    .expect("the server ends the session")
}

async fn next_offer(ws: &mut Ws) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = ws.next().await {
            if let Message::Text(text) = frame.unwrap() {
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == "webrtc-offer" {
                    return frame;
                }
            }
        }
        panic!("the server ended the session without an offer")
    })
    .await
    .expect("an offer")
}

fn assert_failed_without_offer(frames: &[serde_json::Value]) {
    assert!(
        frames.iter().all(|frame| frame["type"] != "webrtc-offer"),
        "no offer: {frames:?}"
    );
    assert!(
        frames
            .iter()
            .any(|frame| frame["type"] == "webrtc-failed" && frame["reason"] == "ice_failed"),
        "typed failure: {frames:?}"
    );
}

async fn start_with_held_apply(
    addr: SocketAddr,
    held: &mut mpsc::UnboundedReceiver<gst::Promise>,
) -> (Ws, gst::Promise) {
    let ws = start(addr).await;
    let apply = tokio::time::timeout(Duration::from_secs(10), held.recv())
        .await
        .expect("the viewer's offer is being applied")
        .unwrap();
    (ws, apply)
}

async fn stop_without_offer(mut ws: Ws) {
    ws.send(Message::text(r#"{"action":"webrtc-stop"}"#))
        .await
        .unwrap();
    let frames = frames_until_end(&mut ws).await;
    assert!(
        frames.iter().all(|frame| frame["type"] != "webrtc-offer"),
        "{frames:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unapplied_offers_fail_and_unanswered_applies_never_pin_the_socket() {
    gst::init().unwrap();
    for factory in [
        "webrtcbin",
        "nicesrc",
        "dtlssrtpenc",
        "srtpenc",
        "rtph264pay",
    ] {
        assert!(
            gst::ElementFactory::find(factory).is_some(),
            "required fixture plugin: {factory}"
        );
    }
    let fault: ApplyFault = glib::Object::new();
    let (held_tx, mut held_rx) = mpsc::unbounded_channel();
    *fault.imp().held.lock() = Some(held_tx);
    let server =
        Arc::new(PreviewServer::new(320, 180).with_remote_preview(2, StunConfig::disabled()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(Arc::clone(&server).serve(listener));
    let publisher = server.publisher();
    tasks.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        for pts in (0i64..).step_by(20_000) {
            tick.tick().await;
            let _ = publisher.send(PreviewEvent::Au(AccessUnit::new(true, pts, keyframe())));
        }
    });

    // Given webrtcbin rejects the offer as its local description.
    *fault.imp().answer.lock() = Answer::Reject;
    // When a viewer starts WebRTC, then it is told the session failed and gets no SDP.
    assert_failed_without_offer(&frames_until_end(&mut start(addr).await).await);

    // Given three quarantined graphs and two viewers admitted before the threshold.
    *fault.imp().answer.lock() = Answer::Hold;
    let mut held = Vec::new();
    for _ in 0..QUARANTINE_LIMIT - 1 {
        let (ws, apply) = start_with_held_apply(addr, &mut held_rx).await;
        stop_without_offer(ws).await;
        held.push(apply);
    }
    let (first, apply) = start_with_held_apply(addr, &mut held_rx).await;
    held.push(apply);
    let (second, apply) = start_with_held_apply(addr, &mut held_rx).await;
    held.push(apply);

    // When those two viewers stop, each frees its slot before the socket ends,
    // so both refusals exercise quarantine admission, not the viewer-slot cap.
    let built = fault.imp().bins.lock().len();
    for (ws, expected) in [(first, 4), (second, 5)] {
        stop_without_offer(ws).await;
        assert_failed_without_offer(&frames_until_end(&mut start(addr).await).await);
        assert_eq!(
            fault.imp().bins.lock().len(),
            built,
            "no webrtcbin after stopping viewer at {expected} quarantined graphs"
        );
    }

    // When the held applies settle, then their graphs are released and the next
    // viewer is offered SDP again.
    let (gone_tx, mut gone) = mpsc::unbounded_channel();
    let mut quarantined = 0;
    for bin in fault
        .imp()
        .bins
        .lock()
        .iter()
        .filter_map(glib::WeakRef::upgrade)
    {
        let gone_tx = gone_tx.clone();
        let _ = bin.add_weak_ref_notify(move || {
            let _ = gone_tx.send(());
        });
        quarantined += 1;
    }
    assert_eq!(
        quarantined, 5,
        "three quarantined graphs plus both already-admitted viewers"
    );
    for apply in held {
        apply.interrupt();
    }
    for _ in 0..quarantined {
        tokio::time::timeout(Duration::from_secs(10), gone.recv())
            .await
            .expect("quarantined graph released once its apply settled");
    }
    *fault.imp().answer.lock() = Answer::Pass;
    let mut ws = start(addr).await;
    let offer = next_offer(&mut ws).await;
    assert!(
        offer["sdp"]
            .as_str()
            .is_some_and(|sdp| sdp.contains("m=video")),
        "{offer}"
    );
    ws.send(Message::text(r#"{"action":"webrtc-stop"}"#))
        .await
        .unwrap();
    frames_until_end(&mut ws).await;
    tasks.shutdown().await;
}
