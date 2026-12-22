//! One end transition per stream identity (`lifecycle-authority` Stop).
//!
//! Every write here happens under `inner`: a targeted Stop's acceptance, an
//! untargeted cause, the end claim and its publication. So a Stop either records
//! its cause before the end freezes it, or it sees the end. The record's
//! `published` cell is the only lock-free mirror, and replies read nothing else.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use cerastream_ipc::events::{Event, StopCause, StopOutcome, StopSettlement, StreamEnd};
use cerastream_ipc::messages::{StreamState, TargetedStopOutcome};
use cerastream_ipc::start_attempt::StartAttemptId;
use parking_lot::Mutex;
use tokio::sync::Notify;

use super::authority::CutIn;
use super::lifecycle::Step;
use super::{Engine, Inner};

const UNPUBLISHED: u8 = 0;
const RELEASED: u8 = 1;
const QUARANTINED: u8 = 2;

/// A claimed end: its publication token, frozen cause, and whether a scoped Stop
/// is owed a `stop_settlement` receipt on the edge that publishes it.
#[derive(Clone)]
pub(super) struct Claim {
    pub(super) token: u64,
    pub(super) outcome: StopOutcome,
    pub(super) cause: StopCause,
    pub(super) receipt: bool,
}

#[derive(Clone)]
enum EndState {
    Open,
    Claimed(Claim),
    Published(StopOutcome),
}

/// One stream identity's Stop facts, shared by its owner, its slot and every
/// reply that holds it.
pub(super) struct StopRecord {
    pub(super) id: StartAttemptId,
    scoped: bool,
    /// The first recorded cause and the end transition; written under `inner`.
    state: Mutex<(Option<StopCause>, EndState)>,
    accepted: AtomicBool,
    /// An operator Stop was accepted, whatever cause was recorded first.
    operator: AtomicBool,
    published: AtomicU8,
    pub(super) deadline: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Signalled after `published` is stored.
    pub(super) changed: Notify,
}

impl StopRecord {
    pub(super) fn new(id: StartAttemptId, scoped: bool) -> Arc<Self> {
        Arc::new(Self {
            id,
            scoped,
            state: Mutex::new((None, EndState::Open)),
            accepted: AtomicBool::new(false),
            operator: AtomicBool::new(false),
            published: AtomicU8::new(UNPUBLISHED),
            deadline: Mutex::new(None),
            changed: Notify::new(),
        })
    }

    pub(super) fn cause(&self) -> Option<StopCause> {
        self.state.lock().0
    }

    pub(super) fn accepted(&self) -> bool {
        self.accepted.load(Ordering::Acquire)
    }

    pub(super) fn operator_accepted(&self) -> bool {
        self.operator.load(Ordering::Acquire)
    }

    /// Whether this record's accepted Stop cuts into `path`: any cause cuts a
    /// launch, an Apply or a live layout write (owner R2); camera paths cut in on
    /// an operator Stop alone until the camera cut-in PR, which changes only that
    /// arm.
    pub(super) fn cuts_in(&self, path: CutIn) -> bool {
        if self.published() == Some(StopOutcome::Quarantined) {
            return true;
        }
        match path {
            CutIn::Launch | CutIn::Apply | CutIn::Layout => self.accepted(),
            CutIn::Camera => self.operator_accepted(),
        }
    }

    /// An accepted Stop owns this identity's projection until its end is claimed
    /// or published as a release; a quarantined identity stays Stopping.
    pub(super) fn owns_projection(&self) -> bool {
        self.accepted()
            && !matches!(
                self.state.lock().1,
                EndState::Claimed(Claim {
                    outcome: StopOutcome::Released,
                    ..
                }) | EndState::Published(StopOutcome::Released)
            )
    }

    pub(super) fn published(&self) -> Option<StopOutcome> {
        match self.published.load(Ordering::Acquire) {
            RELEASED => Some(StopOutcome::Released),
            QUARANTINED => Some(StopOutcome::Quarantined),
            _ => None,
        }
    }

    /// Accepted, and its end not yet published: a Stop is owed progress.
    pub(super) fn stop_owed(&self) -> bool {
        self.accepted() && self.published().is_none()
    }

    /// While `inner` still holds this identity, the runner must retire it: a Stop
    /// is owed its end, or its limit published a quarantine in place while another
    /// operation held lifecycle.
    pub(super) fn exit_owed(&self) -> bool {
        self.stop_owed() || self.published() == Some(StopOutcome::Quarantined)
    }

    /// What a Stop holding this record reports right now.
    pub(super) fn sample(&self) -> TargetedStopOutcome {
        match self.published() {
            Some(StopOutcome::Released) => TargetedStopOutcome::Released,
            Some(StopOutcome::Quarantined) => TargetedStopOutcome::Quarantined,
            None => TargetedStopOutcome::Retiring,
        }
    }
}

pub(super) enum Found {
    /// Accepted while the end is open; the first acceptance waits for the end.
    Held {
        record: Arc<StopRecord>,
        first: bool,
    },
    /// The end is claimed but not yet published.
    Ending(Arc<StopRecord>),
    Ended(StopOutcome),
}

/// The ordering point for Stop and end. Lives in `inner` in this slice.
#[derive(Default)]
pub(super) struct StopLedger {
    next_token: u64,
    /// A claimed end not yet published; it resumes with the same token.
    pub(super) pending: Option<PendingEnd>,
    /// The in-flight Apply's verdict, decided with its Stops under `inner`.
    pub(super) change: verdict::ChangeSlot,
}

impl StopLedger {
    /// The last claim's token: a claim committed since a mark changes it.
    pub(super) fn token(&self) -> u64 {
        self.next_token
    }

    /// The record whose claimed end has not finished publishing, by exact identity.
    pub(super) fn pending_record(&self, id: &StartAttemptId) -> Option<Arc<StopRecord>> {
        self.pending
            .as_ref()
            .filter(|pending| pending.record.id == *id)
            .map(|pending| Arc::clone(&pending.record))
    }

    /// A targeted Stop on a held identity. The cause is recorded first-wins and
    /// `accepted` is stored last, only while the end is open.
    pub(super) fn accept(&self, record: &Arc<StopRecord>, cause: StopCause) -> Found {
        let mut state = record.state.lock();
        match &state.1 {
            EndState::Open => {
                let first = !record.accepted();
                state.0.get_or_insert(cause);
                drop(state);
                if cause == StopCause::Operator {
                    record.operator.store(true, Ordering::Release);
                }
                record.accepted.store(true, Ordering::Release);
                Found::Held {
                    record: Arc::clone(record),
                    first,
                }
            }
            EndState::Claimed(_) => Found::Ending(Arc::clone(record)),
            EndState::Published(outcome) => Found::Ended(*outcome),
        }
    }

    /// An untargeted Stop records `client` on the stream it stops, while its end is open.
    pub(super) fn record_untargeted(&mut self, record: &StopRecord) {
        let mut state = record.state.lock();
        if matches!(state.1, EndState::Open) {
            state.0.get_or_insert(StopCause::Client);
        }
    }

    /// The claim an end takes: Open gets the next token and the frozen cause; the
    /// same outcome resumes the existing claim; anything else is refused. Pure:
    /// `commit_claim` makes it observable in the step that stores its owner.
    fn prepare_claim(
        &self,
        record: &StopRecord,
        outcome: StopOutcome,
        stop_pending: bool,
    ) -> Option<Claim> {
        let state = record.state.lock();
        match &state.1 {
            EndState::Open => Some(Claim {
                token: self.next_token + 1,
                outcome,
                cause: state.0.unwrap_or(StopCause::Engine),
                receipt: record.scoped && (record.accepted() || stop_pending),
            }),
            EndState::Claimed(claim) if claim.outcome == outcome => Some(claim.clone()),
            EndState::Claimed(_) | EndState::Published(_) => None,
        }
    }

    fn commit_claim(&mut self, record: &StopRecord, claim: &Claim) {
        let mut state = record.state.lock();
        state.0.get_or_insert(claim.cause);
        state.1 = EndState::Claimed(claim.clone());
        self.next_token = self.next_token.max(claim.token);
    }

    /// A resuming end's frames show the view its publication commits.
    pub(super) fn pending_releases_slot(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.release_slot)
    }

    /// Claimed to Published for the claim's own token, then the record's mirror.
    fn mark_published(&mut self, record: &StopRecord, token: u64) -> bool {
        let mut state = record.state.lock();
        let EndState::Claimed(claim) = &state.1 else {
            return false;
        };
        if claim.token != token {
            return false;
        }
        let code = match claim.outcome {
            StopOutcome::Released => RELEASED,
            StopOutcome::Quarantined => QUARANTINED,
        };
        state.1 = EndState::Published(claim.outcome);
        record.published.store(code, Ordering::Release);
        true
    }
}

/// A claimed end whose publication has not completed.
#[derive(Clone)]
pub(super) struct PendingEnd {
    record: Arc<StopRecord>,
    claim: Claim,
    edge: Option<Event>,
    /// The retirement slot goes once the end is committed.
    release_slot: bool,
}

/// Where an ending identity is held until its end is stored with its owner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Holder {
    /// `inner`'s current identity: it leaves `inner` in the step that stores its end.
    Current,
    /// Lifecycle is still held; the existing owner stays fenced in place until
    /// the runner can retire it.
    KeptCurrent,
    /// A retirement slot, dropped once the end is committed.
    ReleasedSlot,
    /// A quarantined slot, which keeps the identity.
    KeptSlot,
}

mod ends;
pub(super) mod receipt;
pub(super) mod verdict;
