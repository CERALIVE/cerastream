//! The offer applies a [`WebrtcConsumer`](super::WebrtcConsumer) hands to
//! `webrtcbin`, and when that consumer's graph may reach `Null`.
//!
//! webrtcbin 1.28 closes its ICE agent before joining the thread that applies the
//! offer, and a host candidate that thread emits after the close is freed from
//! uninitialized memory on GStreamer 1.28.0-1.28.7. A graph therefore reaches
//! `Null` only once every apply it started has settled; teardown waits for that at
//! most [`APPLY_SETTLE_BOUND`] and otherwise leaves the graph in quarantine.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::{Condvar, Mutex};

/// How long teardown waits for `webrtcbin` to settle an offer apply before it
/// quarantines the consumer's graph instead.
const APPLY_SETTLE_BOUND: Duration = Duration::from_secs(1);

/// New viewers are refused once this many graphs (4) are quarantined.
/// Already-admitted viewers can still add their graphs, so at most 3 plus the
/// configured viewer slots can accumulate (5 with the default 2 slots).
pub const QUARANTINE_LIMIT: usize = 4;

static QUARANTINED: AtomicUsize = AtomicUsize::new(0);

/// Admit one more consumer, or report how many graphs are quarantined once that
/// reached [`QUARANTINE_LIMIT`].
pub(super) fn admit() -> Result<(), usize> {
    let quarantined = QUARANTINED.load(Ordering::Acquire);
    if quarantined >= QUARANTINE_LIMIT {
        return Err(quarantined);
    }
    Ok(())
}

/// Why [`WebrtcConsumer::create_offer`](super::WebrtcConsumer::create_offer)
/// produced no applied offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OfferFailure {
    /// `webrtcbin` answered the request without a usable offer.
    #[error("webrtcbin did not create an offer")]
    NotCreated,
    /// `webrtcbin` rejected the offer as its local description, or dropped the
    /// request unanswered.
    #[error("webrtcbin did not apply the offer")]
    NotApplied,
}

/// The offer applies one consumer handed to `webrtcbin`. An apply settles when
/// its promise is answered or dropped unanswered.
#[derive(Default)]
pub(super) struct Applies {
    state: Mutex<AppliesState>,
    settled: Condvar,
}

#[derive(Default)]
struct AppliesState {
    closed: bool,
    outstanding: usize,
    quarantined: Option<gst::Pipeline>,
}

impl Applies {
    /// Register one more apply, or `None` once teardown has started.
    pub(super) fn begin(self: &Arc<Self>) -> Option<PendingApply> {
        let mut state = self.state.lock();
        if state.closed {
            return None;
        }
        state.outstanding += 1;
        Some(PendingApply(Arc::clone(self)))
    }

    /// Refuse further applies and bring `pipeline` to `Null` once none is
    /// outstanding. An apply still outstanding after [`APPLY_SETTLE_BOUND`]
    /// leaves the graph PLAYING in quarantine; the apply that settles last
    /// releases it.
    pub(super) fn release(&self, pipeline: &gst::Pipeline) {
        let mut state = self.state.lock();
        state.closed = true;
        let _ = self.settled.wait_while_for(
            &mut state,
            |state| state.outstanding > 0,
            APPLY_SETTLE_BOUND,
        );
        if state.outstanding > 0 {
            QUARANTINED.fetch_add(1, Ordering::AcqRel);
            state.quarantined = Some(pipeline.clone());
            return;
        }
        drop(state);
        let _ = pipeline.set_state(gst::State::Null);
    }
}

/// One outstanding apply; dropping it settles the apply.
pub(super) struct PendingApply(Arc<Applies>);

impl Drop for PendingApply {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.outstanding -= 1;
        if state.outstanding > 0 {
            return;
        }
        self.0.settled.notify_all();
        let Some(pipeline) = state.quarantined.take() else {
            return;
        };
        drop(state);
        // This can run on webrtcbin's own thread, which a `Null` transition joins.
        pipeline.call_async(|pipeline| {
            let _ = pipeline.set_state(gst::State::Null);
            QUARANTINED.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

/// Hands an offer to the caller once `webrtcbin` settled applying it: the SDP
/// when applied, otherwise [`OfferFailure::NotApplied`], including when the
/// request is dropped unanswered.
pub(super) struct OfferDelivery<F: FnOnce(Result<String, OfferFailure>)> {
    on_offer: Option<F>,
    sdp: String,
    _apply: PendingApply,
}

impl<F: FnOnce(Result<String, OfferFailure>)> OfferDelivery<F> {
    pub(super) fn new(on_offer: F, sdp: String, apply: PendingApply) -> Self {
        Self {
            on_offer: Some(on_offer),
            sdp,
            _apply: apply,
        }
    }

    pub(super) fn settle(mut self, reply: Result<Option<&gst::StructureRef>, gst::PromiseError>) {
        let applied =
            matches!(reply, Ok(reply) if reply.is_none_or(|reply| !reply.has_field("error")));
        if let Some(on_offer) = self.on_offer.take() {
            on_offer(if applied {
                Ok(std::mem::take(&mut self.sdp))
            } else {
                Err(OfferFailure::NotApplied)
            });
        }
    }
}

impl<F: FnOnce(Result<String, OfferFailure>)> Drop for OfferDelivery<F> {
    fn drop(&mut self) {
        if let Some(on_offer) = self.on_offer.take() {
            on_offer(Err(OfferFailure::NotApplied));
        }
    }
}
