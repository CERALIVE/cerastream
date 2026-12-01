//! Per-connection WebRTC signaling driver (ADR-0006 §2): bridges one preview-WS
//! connection to a live `webrtcbin` consumer through the pure signaling FSM.
//!
//! cerastream is the offerer. On connect the driver builds a [`WebrtcConsumer`]
//! (tapping the shared encode leg — no second encode), asks `webrtcbin` for an
//! offer, and relays offer/answer + trickle ICE between the browser (over this WS)
//! and `webrtcbin`, routing every step through [`RemoteSessionManager::signal`] so
//! the FSM validates ordering. All teardown funnels through the caller's
//! idempotent `close(id)` (the driver only detaches its consumer here).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex as SyncMutex;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::apply::OfferFailure;
use super::ice::{IceCandidate, IceConnState, StunConfig, WebrtcConsumer};
use super::session::{RemoteSessionManager, ICE_FAILURE_TIMEOUT_MS};
use super::signaling::{PreviewFailureReason, SignalingAction, SignalingInput};
use crate::preview::leg_control::PreviewSourceFailure;
use crate::preview::server::{PreviewEvent, WsRead, WsWrite};
use crate::preview::teardown::PreviewTimings;

const WRITE_DEADLINE: Duration = Duration::from_secs(5);

pub(in crate::preview) async fn write_with_deadline(
    write: impl Future<Output = Result<(), WsError>>,
) -> bool {
    // After a timeout the sink may hold a partial frame. Callers must drop it,
    // not try another send or Close on this connection.
    matches!(
        tokio::time::timeout(WRITE_DEADLINE, write).await,
        Ok(Ok(()))
    )
}

pub(in crate::preview) enum SessionEnd {
    SourceFailed(PreviewSourceFailure),
    NotifyAndDisconnect(Message),
    Close,
    Disconnected,
}

/// A `webrtcbin` signal marshalled off its glib thread into the async loop.
enum FromBin {
    NegotiationNeeded,
    Offer(Result<String, OfferFailure>),
    LocalIce(IceCandidate),
    IceState(IceConnState),
}

/// The client → server signaling frames the driver accepts.
enum ClientFrame {
    Answer(String),
    Ice(IceCandidate),
    Other,
    Stop,
}

/// Own the full WebRTC session lifecycle for one preview-WS connection (ADR-0006
/// §4): the cap check + `webrtcbin` allocation happen here, so a rejected session
/// (cap reached) gets `preview-error:rejected-limit` and NO `webrtcbin` is created.
/// Teardown funnels through the single idempotent `close(id)`.
pub(in crate::preview) async fn run_session<S>(
    write: &mut WsWrite<S>,
    read: &mut WsRead<S>,
    manager: Arc<SyncMutex<RemoteSessionManager>>,
    stun: StunConfig,
    event_rx: &mut broadcast::Receiver<PreviewEvent>,
) -> SessionEnd
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Bind first so the `parking_lot` guard drops before the `.await` below. The
    // manager's stored ICE deadline is inert here (never swept on the server — the
    // driver owns the per-connection deadline), so the `0` now-ms is fine.
    let opened = manager.lock().open(stun.clone(), 0);
    let session_id = match opened {
        Ok(id) => id,
        Err(_) => {
            return SessionEnd::NotifyAndDisconnect(Message::text(
                PreviewSourceFailure::RejectedLimit.to_json(),
            ));
        }
    };
    let end = drive_session(
        write,
        read,
        &session_id,
        event_rx,
        Arc::clone(&manager),
        stun,
    )
    .await;
    manager.lock().close(&session_id);
    end
}

/// Run one WebRTC session for the lifetime of this WS connection. The caller has
/// already reserved the session slot (cap check) and closes it (idempotent) when
/// this returns.
async fn drive_session<S>(
    write: &mut WsWrite<S>,
    read: &mut WsRead<S>,
    session_id: &str,
    event_rx: &mut broadcast::Receiver<PreviewEvent>,
    manager: Arc<SyncMutex<RemoteSessionManager>>,
    stun: StunConfig,
) -> SessionEnd
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let consumer = match WebrtcConsumer::attach(&stun) {
        Ok(consumer) => consumer,
        Err(_) => {
            return signaling_failed(session_id, PreviewFailureReason::IceFailed);
        }
    };

    let (bin_tx, mut bin_rx) = mpsc::unbounded_channel::<FromBin>();
    install_bin_bridges(&consumer, &bin_tx);

    let deadline = tokio::time::sleep(Duration::from_millis(ICE_FAILURE_TIMEOUT_MS));
    tokio::pin!(deadline);

    let mut offer_sent = false;
    let mut offer_requested = false;
    let mut connected = false;
    let mut pending_local_ice: Vec<IceCandidate> = Vec::new();

    let end = 'session: loop {
        tokio::select! {
            Some(signal) = bin_rx.recv() => {
                match signal {
                    FromBin::NegotiationNeeded => {
                        request_offer(&consumer, &bin_tx, &mut offer_requested);
                    }
                    FromBin::Offer(Err(_)) => {
                        let _ = step(&manager, session_id, SignalingInput::IceFailed);
                        break signaling_failed(session_id, PreviewFailureReason::IceFailed);
                    }
                    FromBin::Offer(Ok(sdp)) => {
                        for action in step(&manager, session_id, SignalingInput::LocalOffer(sdp)) {
                            if let SignalingAction::SendOffer(sdp) = action {
                                if !write_with_deadline(write.send(Message::text(offer_frame(session_id, &sdp)))).await {
                                    break 'session SessionEnd::Disconnected;
                                }
                            }
                        }
                        offer_sent = true;
                        for candidate in std::mem::take(&mut pending_local_ice) {
                            if !send_local_ice(&manager, session_id, candidate, write).await {
                                break 'session SessionEnd::Disconnected;
                            }
                        }
                    }
                    FromBin::LocalIce(candidate) => {
                        if offer_sent {
                            if !send_local_ice(&manager, session_id, candidate, write).await {
                                break SessionEnd::Disconnected;
                            }
                        } else {
                            pending_local_ice.push(candidate);
                        }
                    }
                    FromBin::IceState(IceConnState::Connected) => {
                        let _ = step(&manager, session_id, SignalingInput::IceConnected);
                        connected = true;
                        if !write_with_deadline(write.send(Message::text(connected_frame(session_id)))).await {
                            break SessionEnd::Disconnected;
                        }
                    }
                    FromBin::IceState(IceConnState::Failed) => {
                        let _ = step(&manager, session_id, SignalingInput::IceFailed);
                        break signaling_failed(session_id, PreviewFailureReason::IceFailed);
                    }
                }
            }
            event = event_rx.recv() => {
                match event {
                    Ok(PreviewEvent::Au(au)) => {
                        let _ = consumer.push_au(&au);
                        request_offer(&consumer, &bin_tx, &mut offer_requested);
                    }
                    Ok(PreviewEvent::SourceFailed(reason)) => break SessionEnd::SourceFailed(reason),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break SessionEnd::Disconnected,
                }
            }
            incoming = read.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => match parse_client_frame(&text) {
                        ClientFrame::Answer(sdp) => {
                            for action in step(&manager, session_id, SignalingInput::RemoteAnswer(sdp)) {
                                if let SignalingAction::ApplyRemoteAnswer(sdp) = action {
                                    let _ = consumer.set_remote_answer(&sdp);
                                }
                            }
                        }
                        ClientFrame::Ice(candidate) => {
                            for action in step(&manager, session_id, SignalingInput::RemoteCandidate(candidate)) {
                                if let SignalingAction::ApplyRemoteCandidate(candidate) = action {
                                    consumer.add_remote_candidate(&candidate);
                                }
                            }
                        }
                        ClientFrame::Other => {}
                        ClientFrame::Stop => break SessionEnd::Close,
                    },
                    Some(Ok(Message::Ping(payload))) => {
                        if !write_with_deadline(write.send(Message::Pong(payload))).await {
                            break SessionEnd::Disconnected;
                        }
                    }
                    Some(Ok(Message::Close(_))) => break SessionEnd::Close,
                    None | Some(Err(_)) => break SessionEnd::Disconnected,
                    Some(Ok(_)) => {}
                }
            }
            _ = &mut deadline, if !connected => {
                let _ = step(&manager, session_id, SignalingInput::IceFailed);
                break signaling_failed(session_id, PreviewFailureReason::IceTimeout);
            }
        }
    };

    consumer.detach();
    end
}

/// Keep the socket available for control after releasing its media demand.
pub(in crate::preview) async fn drive_failed_control<S>(
    write: &mut WsWrite<S>,
    read: &mut WsRead<S>,
    timings: PreviewTimings,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut ping = tokio::time::interval(timings.ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_pong = Instant::now();
    let mut ping_seq = 0u64;
    loop {
        tokio::select! {
            incoming = read.next() => match incoming {
                Some(Ok(Message::Ping(payload))) => {
                    if !write_with_deadline(write.send(Message::Pong(payload))).await {
                        return;
                    }
                }
                Some(Ok(Message::Pong(_))) => last_pong = Instant::now(),
                Some(Ok(Message::Text(text)))
                    if matches!(parse_client_frame(&text), ClientFrame::Stop) => break,
                Some(Ok(Message::Close(_))) => break,
                None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
            _ = ping.tick() => {
                if last_pong.elapsed() > timings.pong_deadline {
                    return;
                }
                ping_seq += 1;
                if !write_with_deadline(write.send(Message::Ping(ping_seq.to_be_bytes().to_vec().into()))).await {
                    return;
                }
            }
        }
    }
    write_with_deadline(write.close()).await;
}

/// Wire `webrtcbin`'s glib-thread signals into the async `bin_rx`.
fn install_bin_bridges(consumer: &WebrtcConsumer, bin_tx: &mpsc::UnboundedSender<FromBin>) {
    let neg_tx = bin_tx.clone();
    consumer.on_negotiation_needed(move || {
        let _ = neg_tx.send(FromBin::NegotiationNeeded);
    });
    let ice_tx = bin_tx.clone();
    consumer.on_local_ice(move |candidate| {
        let _ = ice_tx.send(FromBin::LocalIce(candidate));
    });
    let state_tx = bin_tx.clone();
    consumer.on_ice_state(move |state| {
        let _ = state_tx.send(FromBin::IceState(state));
    });
}

/// Ask `webrtcbin` for the offer exactly once (idempotent via `offer_requested`).
fn request_offer(
    consumer: &WebrtcConsumer,
    bin_tx: &mpsc::UnboundedSender<FromBin>,
    offer_requested: &mut bool,
) {
    if *offer_requested {
        return;
    }
    *offer_requested = true;
    let offer_tx = bin_tx.clone();
    consumer.create_offer(move |offer| {
        let _ = offer_tx.send(FromBin::Offer(offer));
    });
}

/// Route one local ICE candidate through the FSM and forward it to the browser.
/// The lock is released before the `.await` (never held across it).
async fn send_local_ice<S>(
    manager: &SyncMutex<RemoteSessionManager>,
    session_id: &str,
    candidate: IceCandidate,
    write: &mut WsWrite<S>,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for action in step(
        manager,
        session_id,
        SignalingInput::LocalCandidate(candidate),
    ) {
        if let SignalingAction::SendLocalCandidate(candidate) = action {
            if !write_with_deadline(write.send(Message::text(ice_frame(session_id, &candidate))))
                .await
            {
                return false;
            }
        }
    }
    true
}

/// Feed one signaling input to the session and return the resulting actions. The
/// `parking_lot` guard is dropped inside this call, so no lock is ever held across
/// the caller's `.await`.
fn step(
    manager: &SyncMutex<RemoteSessionManager>,
    session_id: &str,
    input: SignalingInput,
) -> Vec<SignalingAction> {
    manager.lock().signal(session_id, input).unwrap_or_default()
}

fn offer_frame(session_id: &str, sdp: &str) -> String {
    serde_json::json!({ "type": "webrtc-offer", "session_id": session_id, "sdp": sdp }).to_string()
}

fn ice_frame(session_id: &str, candidate: &IceCandidate) -> String {
    serde_json::json!({
        "type": "webrtc-ice",
        "session_id": session_id,
        "candidate": candidate.candidate,
        "sdpMLineIndex": candidate.sdp_m_line_index,
    })
    .to_string()
}

fn connected_frame(session_id: &str) -> String {
    serde_json::json!({ "type": "webrtc-connected", "session_id": session_id }).to_string()
}

fn signaling_failed(session_id: &str, reason: PreviewFailureReason) -> SessionEnd {
    SessionEnd::NotifyAndDisconnect(Message::text(super::failed_frame(Some(session_id), reason)))
}

fn parse_client_frame(text: &str) -> ClientFrame {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return ClientFrame::Other;
    };
    match value.get("action").and_then(serde_json::Value::as_str) {
        Some("webrtc-answer") => value
            .get("sdp")
            .and_then(serde_json::Value::as_str)
            .map_or(ClientFrame::Other, |sdp| {
                ClientFrame::Answer(sdp.to_string())
            }),
        Some("webrtc-ice") => {
            let candidate = value
                .get("candidate")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            // An empty candidate is the advisory end-of-candidates marker (§2): the
            // engine does not block on it, so it is treated as a no-op.
            if candidate.is_empty() {
                ClientFrame::Other
            } else {
                let m_line = value
                    .get("sdpMLineIndex")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
                ClientFrame::Ice(IceCandidate::new(m_line, candidate))
            }
        }
        Some("webrtc-stop") => ClientFrame::Stop,
        _ => ClientFrame::Other,
    }
}
