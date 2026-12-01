//! Live `webrtcbin` consumer behaviour (Task 30 + Todo 15/ADR-0006): attach the
//! remote-preview consumer, feed it Task 27's shared access units, drive a REAL
//! offer/answer + trickle-ICE handshake through the signaling FSM against a second
//! localhost `webrtcbin`, and prove the load-bearing guarantees against a real graph:
//!   1. **Attach / detach (no leak)** — every `webrtcbin` element is present, then
//!      removed *and freed* after the session ends.
//!   2. **Real offer** — `webrtcbin` produces a non-empty H.264 offer SDP (≠ None).
//!   3. **FSM end-to-end** — a real offer/answer traverses [`RemoteSessionManager`]
//!      to `IceConnected` over a localhost `webrtcbin ↔ webrtcbin` loop.
//!   4. **Host-only ICE** — the loop emits ZERO server-reflexive (`srflx`) candidates.
//!   5. **Teardown** — drop-mid-negotiation leaks nothing; double-close is idempotent.
//!
//! Runs for real where `webrtcbin` (gst-plugins-bad + libnice + dtls/srtp) is
//! installed; **skips** (does not fail) when absent — mirroring the preview-leg
//! factory-missing skip. Evidence goes to `CERASTREAM_EVIDENCE_WEBRTC_LIVE` when set.

#![cfg(feature = "webrtc")]

#[path = "webrtc_lifecycle/apply.rs"]
mod apply;
#[path = "webrtc_lifecycle/ownership.rs"]
mod ownership;
#[path = "webrtc_lifecycle/peer.rs"]
mod peer;
use peer::{Answerer, AnswererSig};

use std::sync::mpsc;
use std::time::{Duration, Instant};

use cerastream_core::preview::framing::AccessUnit;
use cerastream_core::preview::{
    IceCandidate, IceConnState, OfferFailure, RemoteSessionManager, SignalingAction,
    SignalingInput, SignalingState, StunConfig, WebrtcConsumer, WEBRTC_ELEMENT_NAMES,
};
use gstreamer as gst;
use gstreamer::prelude::*;

/// The full element set the live loop needs; a missing one means the box lacks the
/// gst-plugins-bad/libnice/dtls/srtp media path and the test skips (never fails).
fn media_path_available() -> bool {
    gst::init().expect("gst init");
    [
        "webrtcbin",
        "nicesrc",
        "dtlssrtpenc",
        "srtpenc",
        "rtph264pay",
    ]
    .iter()
    .all(|e| gst::ElementFactory::find(e).is_some())
}

fn synthetic_keyframe() -> Vec<u8> {
    let sps = [0x67u8, 0x64, 0x00, 0x28, 0xac, 0xd9];
    let pps = [0x68u8, 0xee, 0x3c, 0x80];
    let idr = [0x65u8, 0x88, 0x84, 0x00, 0x10];
    let mut au = Vec::new();
    for nal in [&sps[..], &pps[..], &idr[..]] {
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(nal);
    }
    au
}

/// A `webrtcbin` signal marshalled off its glib thread into the single-threaded pump.
enum OffererSig {
    Offer(Result<String, OfferFailure>),
    LocalIce(IceCandidate),
    State(IceConnState),
}

/// The outcome of one localhost `webrtcbin ↔ webrtcbin` handshake driven through
/// the signaling FSM.
struct LoopOutcome {
    connected: bool,
    offer_seen: bool,
    answer_seen: bool,
    offerer_candidates: Vec<String>,
}

/// Wire the offerer's ICE-candidate and ICE-state signals into `rx`. (The offer is
/// requested explicitly via [`request_offer`] after a keyframe warm-up rather than
/// off `on-negotiation-needed`, which can fire during `attach`'s PLAYING transition
/// — before a caller connects — and be missed.)
fn wire_offerer(
    consumer: &WebrtcConsumer,
) -> (mpsc::Sender<OffererSig>, mpsc::Receiver<OffererSig>) {
    let (tx, rx) = mpsc::channel();
    let ice = tx.clone();
    consumer.on_local_ice(move |candidate| {
        let _ = ice.send(OffererSig::LocalIce(candidate));
    });
    let state = tx.clone();
    consumer.on_ice_state(move |st| {
        let _ = state.send(OffererSig::State(st));
    });
    (tx, rx)
}

/// Feed keyframes so `h264parse → rtph264pay` caps resolve, then ask `webrtcbin`
/// for the offer explicitly (cerastream is the offerer).
fn request_offer(consumer: &WebrtcConsumer, offer_tx: mpsc::Sender<Result<String, OfferFailure>>) {
    warm_up(consumer, 15);
    consumer.create_offer(move |offer| {
        let _ = offer_tx.send(offer);
    });
}

/// Push `frames` synthetic keyframes to prime the encode-leg caps before negotiating.
fn warm_up(consumer: &WebrtcConsumer, frames: i64) {
    for i in 0..frames {
        let _ = consumer.push_au(&AccessUnit::new(true, i * 20_000, synthetic_keyframe()));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Drive the localhost loop: keep the offerer fed with keyframes and relay every
/// SDP/ICE step between the two `webrtcbin`s **through** the FSM until ICE connects
/// or the deadline elapses.
fn drive_loop(
    mgr: &mut RemoteSessionManager,
    id: &str,
    consumer: &WebrtcConsumer,
    o_tx: &mpsc::Sender<OffererSig>,
    o_rx: &mpsc::Receiver<OffererSig>,
    answerer: &Answerer,
    timeout: Duration,
) -> LoopOutcome {
    let deadline = Instant::now() + timeout;
    let mut pts = 300_000i64;
    let mut connected = false;
    let mut offer_seen = false;
    let mut answer_seen = false;
    let mut offer_applied = false;
    let mut candidates = Vec::new();
    let mut pending_local: Vec<IceCandidate> = Vec::new();

    // Prime caps, then request the offer explicitly (see `wire_offerer`).
    warm_up(consumer, 15);
    let offer_tx = o_tx.clone();
    consumer.create_offer(move |offer| {
        let _ = offer_tx.send(OffererSig::Offer(offer));
    });

    while Instant::now() < deadline && !connected {
        let _ = consumer.push_au(&AccessUnit::new(true, pts, synthetic_keyframe()));
        pts += 20_000;

        while let Ok(sig) = o_rx.try_recv() {
            match sig {
                OffererSig::Offer(offer) => {
                    let sdp = offer.expect("webrtcbin applied its offer");
                    offer_seen = true;
                    for action in signal(mgr, id, SignalingInput::LocalOffer(sdp)) {
                        if let SignalingAction::SendOffer(sdp) = action {
                            answerer.accept_offer_and_answer(&sdp);
                        }
                    }
                    offer_applied = true;
                    for candidate in std::mem::take(&mut pending_local) {
                        relay_local_ice(mgr, id, candidate, answerer, &mut candidates);
                    }
                }
                OffererSig::LocalIce(candidate) => {
                    if offer_applied {
                        relay_local_ice(mgr, id, candidate, answerer, &mut candidates);
                    } else {
                        pending_local.push(candidate);
                    }
                }
                OffererSig::State(IceConnState::Connected) => {
                    let _ = signal(mgr, id, SignalingInput::IceConnected);
                    connected = true;
                }
                OffererSig::State(IceConnState::Failed) => {
                    let _ = signal(mgr, id, SignalingInput::IceFailed);
                }
            }
        }

        while let Ok(sig) = answerer.rx.try_recv() {
            match sig {
                AnswererSig::Answer(sdp) => {
                    answer_seen = true;
                    for action in signal(mgr, id, SignalingInput::RemoteAnswer(sdp)) {
                        if let SignalingAction::ApplyRemoteAnswer(sdp) = action {
                            let _ = consumer.set_remote_answer(&sdp);
                        }
                    }
                }
                AnswererSig::LocalIce(mline, candidate) => {
                    let candidate = IceCandidate::new(mline, candidate);
                    for action in signal(mgr, id, SignalingInput::RemoteCandidate(candidate)) {
                        if let SignalingAction::ApplyRemoteCandidate(candidate) = action {
                            consumer.add_remote_candidate(&candidate);
                        }
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(20));
    }

    LoopOutcome {
        connected,
        offer_seen,
        answer_seen,
        offerer_candidates: candidates,
    }
}

fn relay_local_ice(
    mgr: &mut RemoteSessionManager,
    id: &str,
    candidate: IceCandidate,
    answerer: &Answerer,
    collected: &mut Vec<String>,
) {
    collected.push(candidate.candidate.clone());
    for action in signal(mgr, id, SignalingInput::LocalCandidate(candidate)) {
        if let SignalingAction::SendLocalCandidate(candidate) = action {
            answerer.add_remote_ice(candidate.sdp_m_line_index, &candidate.candidate);
        }
    }
}

fn signal(mgr: &mut RemoteSessionManager, id: &str, input: SignalingInput) -> Vec<SignalingAction> {
    mgr.signal(id, input).unwrap_or_default()
}

/// Pump keyframes into the offerer while waiting for a one-shot signal (the offer).
fn pump_recv<T>(consumer: &WebrtcConsumer, rx: &mpsc::Receiver<T>, timeout: Duration) -> Option<T> {
    let deadline = Instant::now() + timeout;
    let mut pts = 0i64;
    while Instant::now() < deadline {
        if let Ok(value) = rx.try_recv() {
            return Some(value);
        }
        let _ = consumer.push_au(&AccessUnit::new(true, pts, synthetic_keyframe()));
        pts += 20_000;
        std::thread::sleep(Duration::from_millis(20));
    }
    rx.try_recv().ok()
}

fn write_evidence(body: &str) {
    eprintln!("{body}");
    if let Ok(path) = std::env::var("CERASTREAM_EVIDENCE_WEBRTC_LIVE") {
        std::fs::write(path, body).expect("write evidence");
    }
}

#[test]
fn webrtc_consumer_attaches_and_detaches_without_leak() {
    if !media_path_available() {
        eprintln!("SKIP webrtc_live: media path (webrtcbin/dtls/srtp/nice) not installed");
        return;
    }

    let consumer = WebrtcConsumer::attach(&StunConfig::default()).expect("attach webrtc consumer");
    let pipeline = consumer.pipeline();
    for name in WEBRTC_ELEMENT_NAMES {
        assert!(
            pipeline.by_name(name).is_some(),
            "attached graph is missing '{name}'"
        );
    }
    consumer
        .push_au(&AccessUnit::new(true, 0, synthetic_keyframe()))
        .expect("push shared-leg access unit");

    let weak = consumer.webrtcbin().downgrade();
    assert!(weak.upgrade().is_some(), "webrtcbin live while attached");
    consumer.detach();
    assert!(
        weak.upgrade().is_none(),
        "webrtcbin must be removed from the graph and freed after session end"
    );
}

#[test]
fn webrtcbin_generates_a_real_offer_sdp_not_none() {
    if !media_path_available() {
        eprintln!("SKIP webrtcbin_generates_a_real_offer_sdp_not_none: media path not installed");
        return;
    }

    let consumer = WebrtcConsumer::attach(&StunConfig::default()).expect("attach");
    let (otx, orx) = mpsc::channel();
    request_offer(&consumer, otx);
    let sdp =
        pump_recv(&consumer, &orx, Duration::from_secs(10)).expect("offer SDP produced (≠ None)");
    let sdp = sdp.expect("webrtcbin applied its offer");

    assert!(!sdp.trim().is_empty(), "offer SDP is non-empty");
    assert!(
        sdp.contains("m=video"),
        "offer advertises a video m-line:\n{sdp}"
    );
    assert!(
        sdp.to_ascii_uppercase().contains("H264"),
        "offer advertises H.264:\n{sdp}"
    );
    consumer.detach();

    write_evidence(&format!(
        "TODO 15 — real webrtcbin offer (≠ None)\n\
         ======================================\n\
         offer non-empty   : yes ({} bytes)\n\
         has m=video       : yes\n\
         advertises H264   : yes\n",
        sdp.len()
    ));
}

#[test]
fn real_offer_answer_flows_through_the_session_fsm_end_to_end() {
    if !media_path_available() {
        eprintln!("SKIP real_offer_answer_flows_through_the_session_fsm_end_to_end: not installed");
        return;
    }

    let mut mgr = RemoteSessionManager::new();
    let id = mgr.open(StunConfig::default(), 0).expect("open session");
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).expect("attach offerer");
    let (o_tx, o_rx) = wire_offerer(&consumer);
    let answerer = Answerer::new();

    let outcome = drive_loop(
        &mut mgr,
        &id,
        &consumer,
        &o_tx,
        &o_rx,
        &answerer,
        Duration::from_secs(25),
    );

    assert!(outcome.offer_seen, "a real webrtcbin offer was produced");
    assert!(outcome.answer_seen, "the peer produced a real answer");
    assert!(
        outcome.connected,
        "a real offer/answer must traverse the FSM to IceConnected"
    );
    assert_eq!(
        mgr.state(&id),
        Some(SignalingState::Connected),
        "the FSM reached Connected end-to-end"
    );
    consumer.detach();

    write_evidence(&format!(
        "TODO 15 — real offer/answer through the session FSM (end-to-end)\n\
         ===============================================================\n\
         webrtcbin offer produced  : {}\n\
         peer answer produced      : {}\n\
         FSM reached Connected     : {}\n\
         peer RTP packets          : {}\n\
         offerer host candidates   : {}\n",
        outcome.offer_seen,
        outcome.answer_seen,
        outcome.connected,
        answerer.received.load(std::sync::atomic::Ordering::Relaxed),
        outcome.offerer_candidates.len(),
    ));
}

#[test]
fn host_only_negotiation_emits_zero_srflx_candidates() {
    if !media_path_available() {
        eprintln!("SKIP host_only_negotiation_emits_zero_srflx_candidates: not installed");
        return;
    }

    let mut mgr = RemoteSessionManager::new();
    let id = mgr.open(StunConfig::default(), 0).expect("open session");
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).expect("attach offerer");
    let (o_tx, o_rx) = wire_offerer(&consumer);
    let answerer = Answerer::new();

    let outcome = drive_loop(
        &mut mgr,
        &id,
        &consumer,
        &o_tx,
        &o_rx,
        &answerer,
        Duration::from_secs(25),
    );

    assert!(
        !outcome.offerer_candidates.is_empty(),
        "host-only ICE must still gather host candidates"
    );
    let srflx: Vec<&String> = outcome
        .offerer_candidates
        .iter()
        .filter(|c| c.contains("typ srflx") || c.contains("typ relay"))
        .collect();
    assert!(
        srflx.is_empty(),
        "host-only default must emit ZERO server-reflexive/relay candidates, got: {srflx:?}"
    );
    consumer.detach();

    write_evidence(&format!(
        "TODO 15 — host-only ICE proof (zero srflx)\n\
         =========================================\n\
         candidates gathered : {}\n\
         srflx/relay count   : 0 (host-only, no STUN)\n\
         sample candidate    : {}\n",
        outcome.offerer_candidates.len(),
        outcome
            .offerer_candidates
            .first()
            .map_or("(none)", String::as_str),
    ));
}

#[test]
fn drop_mid_negotiation_leaks_nothing() {
    if !media_path_available() {
        eprintln!("SKIP drop_mid_negotiation_leaks_nothing: not installed");
        return;
    }

    let mut mgr = RemoteSessionManager::new();
    let id = mgr.open(StunConfig::default(), 0).expect("open session");
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).expect("attach offerer");

    // Produce the offer, register it in the FSM, then drop BEFORE any answer arrives.
    let (otx, orx) = mpsc::channel();
    request_offer(&consumer, otx);
    let sdp = pump_recv(&consumer, &orx, Duration::from_secs(10))
        .expect("offer produced")
        .expect("webrtcbin applied its offer");
    let _ = mgr.signal(&id, SignalingInput::LocalOffer(sdp));
    assert_eq!(mgr.state(&id), Some(SignalingState::AwaitingAnswer));

    let weak = consumer.webrtcbin().downgrade();
    // Drop mid-negotiation: consumer detached + session closed, no answer ever seen.
    consumer.detach();
    assert!(mgr.close(&id), "the mid-negotiation session closes");
    assert_eq!(mgr.active_count(), 0, "no leaked session after mid-drop");
    assert!(
        weak.upgrade().is_none(),
        "webrtcbin freed after a mid-negotiation drop (no leak)"
    );
}

#[test]
fn double_close_live_webrtc_session_is_idempotent() {
    if !media_path_available() {
        eprintln!("SKIP double_close_live_webrtc_session_is_idempotent: not installed");
        return;
    }

    let mut mgr = RemoteSessionManager::new();
    let id = mgr.open(StunConfig::default(), 0).expect("open session");
    let consumer = WebrtcConsumer::attach(&StunConfig::default()).expect("attach");
    consumer
        .push_au(&AccessUnit::new(true, 0, synthetic_keyframe()))
        .expect("push au");

    let weak = consumer.webrtcbin().downgrade();
    // First teardown: detach the live consumer + close the session exactly once.
    consumer.detach();
    assert!(mgr.close(&id), "first close tears the live session down");
    // Second close is a pure no-op — no double NULL transition, no panic.
    assert!(
        !mgr.close(&id),
        "second close of a live session is idempotent"
    );
    assert_eq!(mgr.active_count(), 0);
    assert!(weak.upgrade().is_none(), "webrtcbin freed exactly once");
}
