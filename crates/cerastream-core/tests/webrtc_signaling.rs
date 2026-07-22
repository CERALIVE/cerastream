//! Remote WebRTC preview signaling integration (Task 30), exercised without
//! GStreamer: a simulated browser peer drives the full offer/answer + ICE trickle
//! through [`RemoteSessionManager`], proving —
//!   1. the happy path reaches `Connected` and emits the typed connected event;
//!   2. the session cap rejects a 3rd concurrent session with the typed
//!      `REJECTED_LIMIT`;
//!   3. the ICE-failure path (unreachable STUN + no viable candidates) emits a
//!      typed `PreviewSessionFailed` within the 30 s budget, with no leaked
//!      session.
//!
//! Evidence for the ICE-failure path is written to `CERASTREAM_EVIDENCE_ICE_FAIL`
//! when set (the repo never names the orchestration scratch dir — Rule D); it is
//! always printed to stderr.

#![cfg(feature = "preview")]

use std::path::{Path, PathBuf};

use cerastream_core::config::PreviewConfig;
use cerastream_core::preview::{
    IceCandidate, PreviewFailureReason, RemoteSessionError, RemoteSessionEvent,
    RemoteSessionManager, SignalingAction, SignalingInput, SignalingState, StunConfig,
    ICE_FAILURE_TIMEOUT_MS,
};

/// A simulated browser peer (the role Playwright Chromium plays live): it accepts
/// the cerastream offer and answers, and on a reachable network trickles a
/// candidate that completes ICE. With `reachable = false` it models a filtered
/// network — it answers but no candidate ever yields connectivity.
struct BrowserPeer {
    reachable: bool,
}

impl BrowserPeer {
    fn answer(&self, _offer_sdp: &str) -> String {
        "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n(answer)".to_string()
    }

    fn candidate(&self) -> IceCandidate {
        if self.reachable {
            IceCandidate::new(
                0,
                "candidate:1 1 udp 2122260223 192.168.1.20 50000 typ host",
            )
        } else {
            // A filtered, non-routable candidate that never produces connectivity.
            IceCandidate::new(0, "candidate:1 1 udp 2122260223 203.0.113.1 9 typ host")
        }
    }
}

#[test]
fn remote_session_happy_path_reaches_connected() {
    let mut mgr = RemoteSessionManager::new();
    let peer = BrowserPeer { reachable: true };

    let id = mgr.open(StunConfig::default(), 0).expect("open session");

    // cerastream (webrtcbin) produces the offer.
    let actions = mgr
        .signal(&id, SignalingInput::LocalOffer("v=0 (offer)".into()))
        .unwrap();
    let offer = match actions.as_slice() {
        [SignalingAction::SendOffer(sdp)] => sdp.clone(),
        other => panic!("expected SendOffer, got {other:?}"),
    };
    assert_eq!(mgr.state(&id), Some(SignalingState::AwaitingAnswer));

    // The browser answers and trickles a viable candidate; ICE connects.
    mgr.signal(&id, SignalingInput::RemoteAnswer(peer.answer(&offer)))
        .unwrap();
    mgr.signal(&id, SignalingInput::RemoteCandidate(peer.candidate()))
        .unwrap();
    let connected = mgr.signal(&id, SignalingInput::IceConnected).unwrap();
    assert_eq!(
        connected,
        vec![SignalingAction::Emit(RemoteSessionEvent::Connected {
            session_id: id.clone()
        })]
    );
    assert_eq!(mgr.state(&id), Some(SignalingState::Connected));

    // A connected session is immune to the ICE deadline.
    assert!(mgr
        .poll_ice_timeouts(100 * ICE_FAILURE_TIMEOUT_MS)
        .is_empty());

    assert!(mgr.close(&id));
    assert_eq!(mgr.active_count(), 0);
}

#[test]
fn third_concurrent_session_is_rejected_with_typed_limit() {
    let mut mgr = RemoteSessionManager::new();
    let _a = mgr.open(StunConfig::default(), 0).unwrap();
    let _b = mgr.open(StunConfig::default(), 0).unwrap();
    let err = mgr.open(StunConfig::default(), 0).unwrap_err();
    assert_eq!(err, RemoteSessionError::RejectedLimit { max: 2 });
}

#[test]
fn ice_failure_emits_typed_preview_session_failed_within_budget() {
    let mut mgr = RemoteSessionManager::new();
    let peer = BrowserPeer { reachable: false };

    // Unreachable STUN (host-candidate-only) + a filtered peer candidate.
    let stun = StunConfig::disabled();
    let start_ms = 5_000;
    let id = mgr.open(stun.clone(), start_ms).expect("open session");

    let offer = match mgr
        .signal(&id, SignalingInput::LocalOffer("v=0 (offer)".into()))
        .unwrap()
        .as_slice()
    {
        [SignalingAction::SendOffer(sdp)] => sdp.clone(),
        other => panic!("expected SendOffer, got {other:?}"),
    };
    mgr.signal(&id, SignalingInput::RemoteAnswer(peer.answer(&offer)))
        .unwrap();
    mgr.signal(&id, SignalingInput::RemoteCandidate(peer.candidate()))
        .unwrap();

    // Just before the deadline: still negotiating, no failure.
    let before = start_ms + ICE_FAILURE_TIMEOUT_MS - 1;
    assert!(mgr.poll_ice_timeouts(before).is_empty());
    assert_eq!(mgr.state(&id), Some(SignalingState::Negotiating));

    // At the 30 s deadline: a single typed PreviewSessionFailed(ice_timeout).
    let at = start_ms + ICE_FAILURE_TIMEOUT_MS;
    let events = mgr.poll_ice_timeouts(at);
    assert_eq!(
        events,
        vec![RemoteSessionEvent::Failed {
            session_id: id.clone(),
            reason: PreviewFailureReason::IceTimeout,
        }]
    );
    let elapsed_ms = at - start_ms;
    assert!(
        elapsed_ms <= 30_000,
        "PreviewSessionFailed must arrive within 30 s, got {elapsed_ms} ms"
    );
    assert_eq!(mgr.state(&id), Some(SignalingState::Failed));

    // No leaked session: the deadline is disarmed (no duplicate failures) and the
    // host releases the slot by closing it.
    assert!(mgr
        .poll_ice_timeouts(at + 10 * ICE_FAILURE_TIMEOUT_MS)
        .is_empty());
    assert!(mgr.close(&id));
    assert_eq!(
        mgr.active_count(),
        0,
        "no leaked webrtc session after failure"
    );

    let evidence = format!(
        "TASK 30 — WebRTC remote preview: ICE-failure path\n\
         =================================================\n\
         scenario                        : unreachable STUN ({}) + filtered candidate\n\
         stun-server                     : {}\n\
         session id                      : {id}\n\
         offer sent                      : yes (cerastream is the offerer)\n\
         remote answer applied           : yes\n\
         remote candidate (filtered)     : applied, never connects\n\
         state at deadline-1ms           : Negotiating (no premature failure)\n\
         ICE failure budget (ms)         : {}\n\
         PreviewSessionFailed at (ms)    : {elapsed_ms} (<= 30000)\n\
         failure reason (typed)          : {}\n\
         duplicate-failure sweep         : empty (deadline disarmed)\n\
         session slot after close        : released ({} active ⇒ no leaked webrtcbin)\n\
         note                            : webrtcbin media wiring is gated behind the\n\
         \x20                                 `webrtc` feature + the gst-plugins-bad element;\n\
         \x20                                 this proves the typed failure contract purely.\n",
        "no STUN reachability",
        stun.server_uri().unwrap_or("(none)"),
        ICE_FAILURE_TIMEOUT_MS,
        PreviewFailureReason::IceTimeout.as_str(),
        mgr.active_count(),
    );
    eprintln!("{evidence}");
    if let Ok(path) = std::env::var("CERASTREAM_EVIDENCE_ICE_FAIL") {
        std::fs::write(path, evidence).expect("write evidence");
    }
}

// Todo 15 (ADR-0006 §5/§9): host-only ICE policy — the default config names NO
// STUN server. RED before the §5 default flip (default was Google STUN), GREEN
// after.
#[test]
fn host_only_stun_default_sets_no_stun_server() {
    assert_eq!(
        StunConfig::default().server_uri(),
        None,
        "webrtcbin default must be host-ICE-only (no STUN)"
    );
    assert_eq!(
        PreviewConfig::default().stun_server,
        None,
        "unified config default must be host-ICE-only (no STUN)"
    );
}

// Todo 15 (ADR-0006 §5/§9): the host-only flip must leave NO Google-STUN literal in
// production source. The needle is assembled from parts so this test file is not
// itself a match; only `crates/*/src` trees are scanned (integration tests excluded).
#[test]
fn no_google_stun_literal_survives_in_production_source() {
    let needle = format!("stun://stun.l.{}", "google.com:19302");
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir");

    let mut sources = Vec::new();
    for entry in std::fs::read_dir(crates_dir)
        .expect("read crates")
        .flatten()
    {
        let src = entry.path().join("src");
        if src.is_dir() {
            collect_rs(&src, &mut sources);
        }
    }
    assert!(!sources.is_empty(), "walked no production source files");

    let offenders: Vec<String> = sources
        .iter()
        .filter(|f| {
            std::fs::read_to_string(f)
                .unwrap_or_default()
                .contains(&needle)
        })
        .map(|f| f.display().to_string())
        .collect();
    assert!(
        offenders.is_empty(),
        "Google-STUN literal must not survive in production source: {offenders:?}"
    );
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

// Todo 15 (ADR-0006 §4/§9): exactly-once, idempotent teardown — the first close
// tears the session down, the second is a no-op (never an error), and no slot leaks.
#[test]
fn session_teardown_is_exactly_once_and_idempotent() {
    let mut mgr = RemoteSessionManager::new();
    let id = mgr.open(StunConfig::default(), 0).expect("open session");
    assert_eq!(mgr.active_count(), 1);

    assert!(
        mgr.close(&id),
        "first close tears the session down exactly once"
    );
    assert!(!mgr.close(&id), "second close is an idempotent no-op");
    assert_eq!(mgr.active_count(), 0, "no leaked session after teardown");
}
