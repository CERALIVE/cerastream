//! A connection's one in-flight request, and the dispatch that serves it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::broadcast;

use crate::dispatch::{handle_connected_method, Dispatch, DispatchError, HandshakeConfig};
use crate::engine::EngineControl;
use crate::events::EventEnvelope;
use crate::protocol::{Request, RequestId};
use crate::start_attempt::StartConnection;

/// What the loop needs from a request once its dispatch completes.
pub(super) struct Call {
    pub(super) id: RequestId,
    pub(super) capabilities_call: bool,
    /// A `stop`: its reply ends one hold on optional lines.
    pub(super) stop: bool,
}

/// The one dispatch a connection may have running, held so the connection's
/// `select!` can poll it as a peer of the event arm rather than awaiting it inside
/// the inbound arm.
pub(super) struct InFlight<'a> {
    pub(super) call: Call,
    pub(super) scoped_start: bool,
    /// The call hands the engine this connection's identity.
    pub(super) start_call: bool,
    pub(super) fut: Pin<Box<dyn Future<Output = Result<Dispatch, DispatchError>> + Send + 'a>>,
}

/// Drive the in-flight dispatch to completion; pends forever when there is none.
///
/// Cancellation-safe by construction, which is what makes it usable in a
/// `select!` beside the event arm: the boxed future lives in `inflight`, not in
/// this future, so losing a race merely stops polling it — no progress is lost
/// and no dispatch is ever started twice.
pub(super) async fn drive_inflight<'a>(
    inflight: &mut Option<InFlight<'a>>,
) -> (Call, Result<Dispatch, DispatchError>) {
    let outcome = match inflight.as_mut() {
        Some(entry) => entry.fut.as_mut().await,
        None => std::future::pending().await,
    };
    let request = inflight
        .take()
        .expect("an outcome implies the dispatch was present");
    (request.call, outcome)
}

/// Serve one request. A dispatch holding a lifecycle permit, and every `stop`, runs
/// in its own task: an accepted Stop reaches its outcome even if its connection
/// fails or is closed for a stall, whether or not the engine grants a permit.
pub(super) async fn drive_request(
    engine: Arc<dyn EngineControl>,
    handshake: Arc<HandshakeConfig>,
    handshaked: bool,
    negotiated: Option<StartConnection>,
    req: Request,
) -> Result<Dispatch, DispatchError> {
    let permit = if handshaked
        && matches!(
            req.method.as_str(),
            "start" | "start-verified" | "stop" | "cancel-start" | "change-config"
        ) {
        engine
            .lifecycle_permit()
            .map_err(crate::dispatch::engine_fail)?
    } else {
        None
    };
    let detached = permit.is_some() || req.method == "stop";
    let dispatch = async move {
        let _permit = permit;
        handle_connected_method(
            engine.as_ref(),
            &handshake,
            handshaked,
            negotiated,
            &req.method,
            req.params,
        )
        .await
    };
    if detached {
        return tokio::spawn(dispatch).await.map_err(|error| {
            crate::dispatch::engine_fail(crate::error::EngineError::Internal(format!(
                "lifecycle task failed: {error}"
            )))
        })?;
    }
    dispatch.await
}

pub(super) fn advertises_scoped_start(outcome: &Result<Dispatch, DispatchError>) -> bool {
    let Ok(Dispatch::Reply(value)) = outcome else {
        return false;
    };
    value["features"].as_array().is_some_and(|features| {
        features
            .iter()
            .any(|feature| feature == crate::constants::ATTEMPT_SCOPED_START_FEATURE)
    })
}

/// Await the next event while subscribed; pends forever when not subscribed so the
/// `select!` event arm is simply never ready until a `subscribe-events` lands.
pub(super) async fn next_event(
    sub: &mut Option<broadcast::Receiver<Arc<EventEnvelope>>>,
) -> Option<Result<Arc<EventEnvelope>, broadcast::error::RecvError>> {
    match sub {
        Some(rx) => Some(rx.recv().await),
        None => std::future::pending().await,
    }
}
