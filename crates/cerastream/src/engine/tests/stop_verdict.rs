use std::collections::BTreeSet;
use std::sync::Arc;

use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use cerastream_ipc::config_change::{CHANGE_RECEIPT_DUPLICATE, CHANGE_RECEIPT_KEY_REQUIRED};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::StopCause;
use cerastream_ipc::messages::{ChangeConfigParams, ChangeReceipt, ConfigChangePhase, StreamState};
use cerastream_ipc::start_attempt::StartAttemptId;
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};
use parking_lot::Mutex;

use super::{ChangeSlot, Terminal, REASON_INTERNAL_ERROR};
use crate::engine::audio_mix::{Fence, Opening};
use crate::engine::authority::CutIn;
use crate::engine::lifecycle::Step;
use crate::engine::start_attempt::LegacyStream;
use crate::engine::stop_ledger::receipt::CAPACITY;
use crate::engine::stop_ledger::{Found, StopRecord};
use crate::engine::{Engine, Inner, Session};

const ATTEMPT: &str = "cc-1";

fn terminal(phase: ConfigChangePhase, reason: Option<&str>) -> Terminal {
    Terminal {
        locked_size: None,
        phase,
        reason: reason.map(str::to_string),
    }
}

fn applied() -> Terminal {
    terminal(ConfigChangePhase::Applied, None)
}

fn stream() -> LegacyStream {
    LegacyStream::new().expect("stream identity")
}

/// A fresh engine holding `stream` as its current legacy identity: what the
/// one cut-in rule and the projection read.
fn engine_holding(stream: LegacyStream) -> Arc<Engine> {
    let engine = Engine::new(Config::default(), HardwareKind::Rk3588);
    engine.inner.lock().legacy_stream = Some(stream);
    Arc::new(engine)
}

fn holding(stream: LegacyStream) -> Arc<Mutex<Inner>> {
    Arc::clone(&engine_holding(stream).inner)
}

struct StubTransport;

impl Transport for StubTransport {
    fn start(&self, _config: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }

    fn stop(&self) {}
}

/// The acceptance cut as one `inner` section: the ledger's accept, then the
/// verdict reads the found record's cut-in rule for its own path. Returns the
/// ledger's answer and whether the verdict was decided.
fn accept(
    inner: &Inner,
    change: &mut ChangeSlot,
    record: &Arc<StopRecord>,
    cause: StopCause,
) -> (Found, bool) {
    let found = inner.stop_ledger.accept(record, cause);
    let decided = change.stop_accepted(&found);
    (found, decided)
}

/// The verdict's transition table, every call standing for one `inner`
/// section: a Stop held on the change's own stream decides `stopped` whatever
/// its cause (owner decision R2), a Stop on an identity the engine does not
/// hold decides nothing, and a decided verdict refuses every later move.
#[test]
fn any_accepted_stop_on_the_changes_stream_decides_it() {
    for cause in [StopCause::Client, StopCause::Operator] {
        let (change_stream, other) = (stream(), stream());
        let (id, record) = (change_stream.id.clone(), Arc::clone(&change_stream.record));
        let state = holding(change_stream);
        let inner = state.lock();
        let mut change = ChangeSlot::default();
        assert!(change.admit(ATTEMPT, Some(id.clone()), CutIn::Apply, false));
        assert!(!change.admit("cc-2", Some(id.clone()), CutIn::Apply, false));
        assert!(change.is_open(ATTEMPT));

        let (_, elsewhere) = accept(&inner, &mut change, &other.record, cause);
        assert!(
            !elsewhere,
            "a {cause:?} Stop on another identity decided the change"
        );
        assert!(change.mark_applying(ATTEMPT));
        assert_eq!(change.owed(), None);
        let (_, decided) = accept(&inner, &mut change, &record, cause);
        assert!(
            decided,
            "a {cause:?} Stop on the change's stream did not decide it"
        );
        let (_, again) = accept(&inner, &mut change, &record, StopCause::Operator);
        assert!(!again);
        assert_eq!(change.settled(ATTEMPT), Some(Terminal::stopped()));
        assert_eq!(
            change.reserve_install(ATTEMPT, applied()),
            Err(Terminal::stopped())
        );
        assert_eq!(change.decide(ATTEMPT, applied()), Terminal::stopped());
        assert!(!change.mark_applying(ATTEMPT));
        assert_eq!(
            change.owed(),
            Some((ATTEMPT.to_string(), Terminal::stopped()))
        );
        change.mark_announced();
        assert_eq!(change.owed(), None);
        assert_eq!(change.release(ATTEMPT), None);
        assert!(change.admit("cc-2", Some(id), CutIn::Apply, false));
    }
}

/// Only the change's own stream decides it: a Stop that cuts into the identity
/// the engine holds now leaves a change admitted for another stream undecided.
#[test]
fn a_stop_on_another_held_identity_leaves_the_change_undecided() {
    let held = stream();
    let record = Arc::clone(&held.record);
    let state = holding(held);
    let inner = state.lock();
    let mut change = ChangeSlot::default();
    assert!(change.admit(ATTEMPT, Some(stream().id), CutIn::Layout, false));

    let (found, decided) = accept(&inner, &mut change, &record, StopCause::Operator);

    assert!(matches!(found, Found::Held { .. }) && inner.stop_cuts_in(CutIn::Layout));
    assert!(!decided, "a Stop on another identity decided the change");
    assert!(change.is_open(ATTEMPT));
}

/// An installed verdict is final: a later Stop on its own stream changes
/// nothing, and the release owes the installed terminal until it is announced.
#[test]
fn an_installed_change_outlives_a_later_stop() {
    let change_stream = stream();
    let (id, record) = (change_stream.id.clone(), Arc::clone(&change_stream.record));
    let state = holding(change_stream);
    let mut installed = ChangeSlot::default();
    assert!(installed.admit(ATTEMPT, Some(id), CutIn::Apply, false));
    assert!(installed.mark_applying(ATTEMPT));
    assert_eq!(installed.reserve_install(ATTEMPT, applied()), Ok(()));
    let (_, late) = accept(&state.lock(), &mut installed, &record, StopCause::Operator);
    assert!(!late);
    assert_eq!(
        installed.reserve_install(ATTEMPT, applied()),
        Err(applied())
    );
    assert_eq!(installed.release(ATTEMPT), Some(applied()));
}

/// The release owes `internal_error` for an undecided change that published
/// `applying`, and `stopped` only once `applying` went out.
#[test]
fn the_release_owes_only_what_applying_promised() {
    let mut unwound = ChangeSlot::default();
    assert!(unwound.admit(ATTEMPT, Some(stream().id), CutIn::Apply, false));
    assert!(unwound.mark_applying(ATTEMPT));
    assert_eq!(unwound.release(ATTEMPT), Some(Terminal::internal_error()));

    let fresh = stream();
    let (id, record) = (fresh.id.clone(), Arc::clone(&fresh.record));
    let state = holding(fresh);
    let mut quiet = ChangeSlot::default();
    assert!(quiet.admit(ATTEMPT, Some(id), CutIn::Apply, false));
    let (_, early) = accept(&state.lock(), &mut quiet, &record, StopCause::Client);
    assert!(early);
    assert_eq!(
        quiet.owed(),
        None,
        "stopped is owed only once applying went out"
    );
    assert!(!quiet.mark_applying(ATTEMPT));
    assert_eq!(quiet.release(ATTEMPT), None);
}

/// The receipt a settled verdict reads as.
fn kept(terminal: &Terminal) -> ChangeReceipt {
    ChangeReceipt::Settled {
        locked_size: terminal.locked_size.clone(),
        phase: terminal.phase,
        reason: terminal.reason.clone(),
    }
}

/// A receipt-keeping change on `id`, as `change-config` asks for one.
fn receipt_request(id: &StartAttemptId, attempt: &str) -> ChangeConfigParams {
    ChangeConfigParams {
        stream_id: Some(id.clone()),
        attempt_id: Some(attempt.to_string().try_into().expect("attempt id")),
        receipt: true,
        resolution: Some("1280x720".into()),
        ..ChangeConfigParams::default()
    }
}

/// The receipt is written in the section that installs the verdict, outlives
/// its release, a later Stop and a later change, and only its exact key reads it.
#[test]
fn an_installed_receipt_outlives_its_release_and_a_later_stop() {
    let change_stream = stream();
    let (id, record) = (change_stream.id.clone(), Arc::clone(&change_stream.record));
    let state = holding(change_stream);
    let mut change = ChangeSlot::default();
    assert!(change.admit(ATTEMPT, Some(id.clone()), CutIn::Apply, true));
    assert_eq!(change.receipts.lookup(&id, ATTEMPT), ChangeReceipt::Pending);
    assert!(change.mark_applying(ATTEMPT));
    assert_eq!(change.reserve_install(ATTEMPT, applied()), Ok(()));
    assert_eq!(change.receipts.lookup(&id, ATTEMPT), kept(&applied()));
    let (_, late) = accept(&state.lock(), &mut change, &record, StopCause::Operator);
    assert!(!late);
    assert_eq!(change.release(ATTEMPT), Some(applied()));

    let later = stream().id;
    assert!(change.admit("cc-2", Some(later.clone()), CutIn::Apply, true));
    assert_eq!(
        change.decide("cc-2", Terminal::stopped()),
        Terminal::stopped()
    );
    assert_eq!(change.release("cc-2"), None);
    assert_eq!(change.receipts.lookup(&id, ATTEMPT), kept(&applied()));
    assert_eq!(
        change.receipts.lookup(&later, "cc-2"),
        kept(&Terminal::stopped())
    );
    assert_eq!(
        change.receipts.lookup(&later, ATTEMPT),
        ChangeReceipt::NotFound
    );
    assert_eq!(change.receipts.lookup(&id, "cc-2"), ChangeReceipt::NotFound);
}

/// A Stop of either cause a consumer sends that wins the change before its
/// install keeps `stopped`, and nothing after it rewrites the receipt.
#[test]
fn a_stop_of_either_cause_keeps_stopped_in_the_receipt() {
    for cause in [StopCause::Operator, StopCause::Reconfigure] {
        let change_stream = stream();
        let (id, record) = (change_stream.id.clone(), Arc::clone(&change_stream.record));
        let state = holding(change_stream);
        let mut change = ChangeSlot::default();
        assert!(change.admit(ATTEMPT, Some(id.clone()), CutIn::Apply, true));
        assert!(change.mark_applying(ATTEMPT));
        let (_, decided) = accept(&state.lock(), &mut change, &record, cause);
        assert!(decided, "a {cause:?} Stop did not decide the change");
        assert_eq!(
            change.receipts.lookup(&id, ATTEMPT),
            kept(&Terminal::stopped()),
            "{cause:?}"
        );
        assert_eq!(
            change.reserve_install(ATTEMPT, applied()),
            Err(Terminal::stopped())
        );
        let (_, again) = accept(&state.lock(), &mut change, &record, StopCause::Operator);
        assert!(!again);
        change.mark_announced();
        assert_eq!(change.release(ATTEMPT), None);
        assert_eq!(
            change.receipts.lookup(&id, ATTEMPT),
            kept(&Terminal::stopped()),
            "{cause:?}"
        );
    }
}

/// An undecided change keeps only what `applying` promised: the release's
/// `internal_error` once `applying` went out, and no receipt for a change
/// refused before it.
#[test]
fn an_undecided_release_keeps_only_what_applying_promised() {
    let id = stream().id;
    let mut change = ChangeSlot::default();
    assert!(change.admit(ATTEMPT, Some(id.clone()), CutIn::Apply, true));
    assert!(change.mark_applying(ATTEMPT));
    assert_eq!(change.release(ATTEMPT), Some(Terminal::internal_error()));
    assert_eq!(
        change.receipts.lookup(&id, ATTEMPT),
        kept(&Terminal::internal_error())
    );

    assert!(change.admit("cc-2", Some(id.clone()), CutIn::Apply, true));
    assert_eq!(change.release("cc-2"), None);
    assert_eq!(
        change.receipts.lookup(&id, "cc-2"),
        ChangeReceipt::NotFound,
        "a change refused before applying kept a receipt"
    );
}

/// Admission refuses a receipt-keeping change without its exact key, or one
/// that reuses a kept key, and refuses one more at the bound rather than drop
/// an unacknowledged receipt. A change that keeps none is never refused for it.
#[test]
fn receipt_admission_refuses_rather_than_evicts() {
    let id = stream().id;
    let mut change = ChangeSlot::default();
    for n in 0..CAPACITY {
        let attempt = format!("fill-{n}");
        let admitted = change.receipts.admission(&receipt_request(&id, &attempt));
        assert!(matches!(admitted, Ok(true)), "{attempt}: {admitted:?}");
        assert!(change.admit(&attempt, Some(id.clone()), CutIn::Apply, true));
        assert_eq!(change.decide(&attempt, applied()), applied());
        assert_eq!(change.release(&attempt), None);
    }
    let full = change.receipts.admission(&receipt_request(&id, "over"));
    assert!(
        matches!(full, Err(EngineError::ChangeReceiptCapacity)),
        "{full:?}"
    );
    for n in 0..CAPACITY {
        assert_eq!(
            change.receipts.lookup(&id, &format!("fill-{n}")),
            kept(&applied())
        );
    }
    let legacy = ChangeConfigParams {
        receipt: false,
        ..receipt_request(&id, "over")
    };
    assert!(matches!(change.receipts.admission(&legacy), Ok(false)));
    let duplicate = change.receipts.admission(&receipt_request(&id, "fill-0"));
    assert!(
        matches!(&duplicate, Err(EngineError::ParamsInvalid(message)) if message.starts_with(CHANGE_RECEIPT_DUPLICATE)),
        "{duplicate:?}"
    );
    for missing in [
        ChangeConfigParams {
            stream_id: None,
            ..receipt_request(&id, "over")
        },
        ChangeConfigParams {
            attempt_id: None,
            ..receipt_request(&id, "over")
        },
    ] {
        let refused = change.receipts.admission(&missing);
        assert!(
            matches!(&refused, Err(EngineError::ParamsInvalid(message)) if message.starts_with(CHANGE_RECEIPT_KEY_REQUIRED)),
            "{refused:?}"
        );
    }
    assert!(change.receipts.acknowledge(&id, "fill-0"));
    assert!(matches!(
        change.receipts.admission(&receipt_request(&id, "over")),
        Ok(true)
    ));
}

/// An acknowledgement retires only a settled receipt under its exact key, and
/// a repeated one retires nothing: a pending receipt stays.
#[test]
fn an_acknowledgement_retires_only_a_settled_receipt() {
    let id = stream().id;
    let mut change = ChangeSlot::default();
    assert!(change.admit(ATTEMPT, Some(id.clone()), CutIn::Apply, true));
    assert!(!change.receipts.acknowledge(&id, ATTEMPT));
    assert_eq!(change.receipts.lookup(&id, ATTEMPT), ChangeReceipt::Pending);
    assert_eq!(change.decide(ATTEMPT, applied()), applied());
    assert_eq!(change.release(ATTEMPT), None);
    assert!(!change.receipts.acknowledge(&stream().id, ATTEMPT));
    assert!(change.receipts.acknowledge(&id, ATTEMPT));
    assert_eq!(
        change.receipts.lookup(&id, ATTEMPT),
        ChangeReceipt::NotFound
    );
    assert!(!change.receipts.acknowledge(&id, ATTEMPT));
}

/// A change that keeps no receipt never touches one kept under the same key.
#[test]
fn a_change_without_a_receipt_never_rewrites_one() {
    let id = stream().id;
    let mut change = ChangeSlot::default();
    assert!(change.admit(ATTEMPT, Some(id.clone()), CutIn::Apply, true));
    assert_eq!(change.reserve_install(ATTEMPT, applied()), Ok(()));
    assert_eq!(change.release(ATTEMPT), None);
    assert!(change.admit(ATTEMPT, Some(id.clone()), CutIn::Apply, false));
    assert!(change.mark_applying(ATTEMPT));
    assert_eq!(change.release(ATTEMPT), Some(Terminal::internal_error()));
    assert_eq!(change.receipts.lookup(&id, ATTEMPT), kept(&applied()));
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// A rebuild Apply: staging, then one commit.
    Full,
    /// A layout-only Apply: a forward write outside `inner`, then the install.
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    OperatorOnChange,
    OperatorOnOther,
    ClientOnChange,
}

/// Where the Apply is: each step is one `inner` section, or one native call
/// made outside it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pc {
    Admit,
    Applying,
    Work,
    Commit,
    Layout,
    Permit,
    Write,
    Install,
    Compensate,
    Undo,
    Restored(bool),
    Announce,
    Unwound,
    Retire,
    Done,
}

#[derive(Clone, Copy, Debug)]
enum Move {
    Apply(u8),
    Stop,
    DropRpc,
    DropCustody,
    Teardown,
}

#[derive(Clone, Debug, PartialEq)]
enum Event {
    Applying,
    Terminal(Terminal),
}

#[derive(Clone, Debug, PartialEq)]
enum Reply {
    Refused,
    Ended(Terminal),
}

/// One schedule's state: the production ledger, verdict and fence, plus what
/// the engine glue around them did.
struct World {
    kind: Kind,
    stop: Option<Stop>,
    /// The change asks the engine to keep its receipt.
    receipt: bool,
    /// The receipt as first read settled.
    kept: Option<ChangeReceipt>,
    /// A fresh engine holding the change's stream: the production ledger, the
    /// one cut-in rule and the projection writer live there.
    engine: Arc<Engine>,
    change: ChangeSlot,
    fence: Arc<Fence>,
    change_id: StartAttemptId,
    change_record: Arc<StopRecord>,
    other_stream: LegacyStream,
    pc: Pc,
    events: Vec<Event>,
    reply: Option<Reply>,
    in_flight: bool,
    rpc_held: bool,
    custody: Option<Opening>,
    permit: Option<Opening>,
    stopped: bool,
    /// A Stopping edge went out while a decided terminal was still owed.
    edge_before_terminal: bool,
    torn_down: bool,
    faulted: bool,
    layout_dirty: bool,
    admissions: usize,
    installs: usize,
    undos: usize,
    /// The counters when a Stop on the change met its undecided verdict.
    cut: Option<(usize, usize, usize)>,
    /// The undo count when the change installed.
    installed_at: Option<usize>,
    settled: Option<Terminal>,
}

impl World {
    /// `Full` stands for the rebuild window, after the teardown took the graph
    /// (no session, Idle); `Live` for the layout write on the live graph (a
    /// session, Streaming): the projection's carve-out.
    fn new(kind: Kind, stop: Option<Stop>, receipt: bool) -> Self {
        let mut change_stream = stream();
        // A change runs on a committed stream, so the change holds the identity.
        change_stream.mark_committed();
        let (change_id, change_record) =
            (change_stream.id.clone(), Arc::clone(&change_stream.record));
        let engine = engine_holding(change_stream);
        if kind == Kind::Live {
            gstreamer::init().expect("GStreamer initializes");
            let mut inner = engine.inner.lock();
            inner.session = Some(Session::fake(Arc::new(StubTransport)));
            inner.state = StreamState::Streaming;
        }
        Self {
            kind,
            stop,
            receipt,
            kept: None,
            change: ChangeSlot::default(),
            fence: Arc::default(),
            change_id,
            change_record,
            engine,
            other_stream: stream(),
            pc: Pc::Admit,
            events: Vec::new(),
            reply: None,
            in_flight: false,
            rpc_held: false,
            custody: None,
            permit: None,
            stopped: false,
            edge_before_terminal: false,
            torn_down: false,
            faulted: false,
            layout_dirty: false,
            admissions: 0,
            installs: 0,
            undos: 0,
            cut: None,
            installed_at: None,
            settled: None,
        }
    }

    fn options(&self) -> u8 {
        match self.pc {
            Pc::Work | Pc::Write | Pc::Install | Pc::Undo => 2,
            Pc::Commit => 3,
            Pc::Announce if !self.faulted => 2,
            Pc::Done => 0,
            _ => 1,
        }
    }

    fn moves(&self) -> Vec<Move> {
        let mut moves: Vec<Move> = (0..self.options()).map(Move::Apply).collect();
        if self.stop.is_some() && !self.stopped {
            moves.push(Move::Stop);
        }
        if self.pc == Pc::Done {
            if self.rpc_held {
                moves.push(Move::DropRpc);
            }
            if self.custody.is_some() {
                moves.push(Move::DropCustody);
            }
            if self.teardown_due() {
                moves.push(Move::Teardown);
            }
        }
        moves
    }

    fn stop_on_change(&self) -> bool {
        self.stopped
            && matches!(
                self.stop,
                Some(Stop::OperatorOnChange | Stop::ClientOnChange)
            )
    }

    /// The runner's exit for the accepted stream: once the Apply released
    /// lifecycle, after every registration on the graph dropped.
    fn teardown_due(&self) -> bool {
        self.stop_on_change() && !self.torn_down && !self.rpc_held && self.fence.openings() == 0
    }

    fn run(&mut self, step: Move) {
        match step {
            Move::Apply(option) => self.pc = self.apply(option),
            Move::Stop => self.accept_stop(),
            Move::DropRpc => {
                self.rpc_held = false;
                self.release_holder();
            }
            Move::DropCustody => {
                self.custody = None;
                self.release_holder();
            }
            Move::Teardown => {
                self.fence.retire();
                self.torn_down = true;
                // The runner's exit takes the graph and projects the end.
                let engine = Arc::clone(&self.engine);
                let mut inner = engine.inner.lock();
                inner.session = None;
                self.project(&engine, &mut inner, StreamState::Idle, Step::Ending);
            }
        }
    }

    /// `Graph::register` on the layout path: refused once an accepted Stop cuts
    /// into it (the production rule), or once teardown retired the fence.
    fn register(&mut self) -> Option<Opening> {
        if self.engine.inner.lock().stop_cuts_in(CutIn::Layout) {
            return None;
        }
        let opening = self.fence.open()?;
        self.admissions += 1;
        Some(opening)
    }

    /// The one announcing section: publish what is owed, then mark it. A
    /// faulted publish unwinds before sending and leaves it owed.
    fn announce(&mut self, fault: bool) -> bool {
        let Some((_, owed)) = self.change.owed() else {
            return true;
        };
        if fault {
            self.faulted = true;
            return false;
        }
        self.events.push(Event::Terminal(owed));
        self.change.mark_announced();
        true
    }

    fn end(&mut self, terminal: Terminal) -> Pc {
        self.reply = Some(Reply::Ended(terminal));
        Pc::Announce
    }

    /// `ChangeClaim::drop` once its last holder is gone.
    fn release_holder(&mut self) {
        if self.rpc_held || self.custody.is_some() {
            return;
        }
        self.announce(false);
        if let Some(owed) = self.change.release(ATTEMPT) {
            self.events.push(Event::Terminal(owed));
        }
        self.in_flight = false;
        self.engine.inner.lock().change_in_flight = false;
    }

    /// `end_unrestored` phase 1, or the unwind of a change already decided.
    fn end_unrestored(&mut self, reason: &str) -> Pc {
        let decided = self.change.settled(ATTEMPT).is_some();
        let outcome = self.change.decide(
            ATTEMPT,
            terminal(ConfigChangePhase::RollbackFailed, Some(reason)),
        );
        self.announce(false);
        self.reply = Some(Reply::Ended(outcome));
        if decided {
            Pc::Done
        } else {
            Pc::Retire
        }
    }

    fn refused(&mut self) -> Pc {
        let outcome = self.change.decide(
            ATTEMPT,
            terminal(ConfigChangePhase::Reverted, Some("refused")),
        );
        self.end(outcome)
    }

    fn apply(&mut self, option: u8) -> Pc {
        match self.pc {
            Pc::Admit => {
                let path = match self.kind {
                    Kind::Full => CutIn::Apply,
                    Kind::Live => CutIn::Layout,
                };
                // The claim section reads the Apply path for every change, as production does.
                let mut inner = self.engine.inner.lock();
                if inner.stop_cuts_in(CutIn::Apply)
                    || !self
                        .change
                        .admit(ATTEMPT, Some(self.change_id.clone()), path, self.receipt)
                {
                    self.reply = Some(Reply::Refused);
                    return Pc::Done;
                }
                inner.change_in_flight = true;
                drop(inner);
                self.in_flight = true;
                self.rpc_held = true;
                Pc::Applying
            }
            Pc::Applying => {
                if !self.change.mark_applying(ATTEMPT) {
                    self.reply = Some(Reply::Refused);
                    return Pc::Done;
                }
                self.events.push(Event::Applying);
                match self.kind {
                    Kind::Full => Pc::Work,
                    Kind::Live => Pc::Layout,
                }
            }
            Pc::Work if option == 0 => Pc::Commit,
            Pc::Work => Pc::Unwound,
            Pc::Commit if option == 2 => {
                let outcome = self.change.decide(
                    ATTEMPT,
                    terminal(ConfigChangePhase::Reverted, Some("gate failed")),
                );
                self.end(outcome)
            }
            Pc::Commit | Pc::Install => match self.change.reserve_install(ATTEMPT, applied()) {
                Ok(()) => {
                    self.installs += 1;
                    self.installed_at = Some(self.undos);
                    match (option, self.kind) {
                        (0, _) => self.end(applied()),
                        (_, Kind::Full) => Pc::Unwound,
                        (_, Kind::Live) => Pc::Compensate,
                    }
                }
                Err(outcome) => self.end(outcome),
            },
            Pc::Layout | Pc::Permit => match self.register() {
                Some(opening) if self.pc == Pc::Layout => {
                    self.custody = Some(opening);
                    Pc::Permit
                }
                Some(opening) => {
                    self.permit = Some(opening);
                    Pc::Write
                }
                None => self.refused(),
            },
            Pc::Write => {
                self.permit = None;
                self.layout_dirty = true;
                if option == 0 {
                    Pc::Install
                } else {
                    Pc::Compensate
                }
            }
            Pc::Compensate => match self.change.settled(ATTEMPT) {
                Some(outcome) => self.end(outcome),
                None => match self.register() {
                    Some(opening) => {
                        self.permit = Some(opening);
                        self.undos += 1;
                        Pc::Undo
                    }
                    None => self.refused(),
                },
            },
            Pc::Undo => {
                self.permit = None;
                self.layout_dirty &= option != 0;
                Pc::Restored(option == 0)
            }
            Pc::Restored(true) => {
                let outcome = self.change.decide(
                    ATTEMPT,
                    terminal(ConfigChangePhase::Reverted, Some("write failed")),
                );
                self.end(outcome)
            }
            Pc::Restored(false) => self.end_unrestored("composition layout undo refused"),
            Pc::Announce => {
                if self.announce(option == 1) {
                    Pc::Done
                } else {
                    Pc::Unwound
                }
            }
            Pc::Unwound => self.end_unrestored(REASON_INTERNAL_ERROR),
            Pc::Retire | Pc::Done => Pc::Done,
        }
    }

    /// Production's writer: derive, write, and note a Stopping edge that went
    /// out while a decided terminal was still owed (B2.4 rule 4).
    fn project(&mut self, engine: &Engine, inner: &mut Inner, base: StreamState, step: Step) {
        let entering = inner.state != StreamState::Stopping;
        if engine.project(inner, base, step) == StreamState::Stopping && entering {
            self.edge_before_terminal |= self.change.owed().is_some();
        }
    }

    /// The acceptance cut, as one `inner` section: the ledger's accept, the
    /// verdict, its announcement and the projection production derives, in
    /// production's order. The model offers no ledger-only accept.
    fn accept_stop(&mut self) {
        let (record, cause) = match self.stop.expect("a Stop in this scenario") {
            Stop::OperatorOnChange => (Arc::clone(&self.change_record), StopCause::Operator),
            Stop::OperatorOnOther => (Arc::clone(&self.other_stream.record), StopCause::Operator),
            Stop::ClientOnChange => (Arc::clone(&self.change_record), StopCause::Client),
        };
        let undecided = self.change.is_open(ATTEMPT);
        let engine = Arc::clone(&self.engine);
        let mut inner = engine.inner.lock();
        let (found, _) = accept(&inner, &mut self.change, &record, cause);
        if matches!(found, Found::Held { .. }) {
            // Whatever is owed goes out before the edge: this Stop's `stopped`, or
            // an installed terminal whose announcement unwound.
            self.announce(false);
            let (base, step) = (inner.state, inner.holding_step());
            self.project(&engine, &mut inner, base, step);
        }
        drop(inner);
        if undecided
            && matches!(
                self.stop,
                Some(Stop::OperatorOnChange | Stop::ClientOnChange)
            )
        {
            self.cut = Some((self.admissions, self.installs, self.undos));
        }
        self.stopped = true;
    }

    fn terminals(&self) -> Vec<&Terminal> {
        self.events
            .iter()
            .filter_map(|event| match event {
                Event::Terminal(terminal) => Some(terminal),
                Event::Applying => None,
            })
            .collect()
    }

    fn check_step(&mut self) -> Result<(), String> {
        if self.terminals().len() > 1 {
            return Err(format!("I1: more than one terminal {:?}", self.events));
        }
        if let Some(cut) = self.cut {
            if (self.admissions, self.installs, self.undos) != cut {
                return Err(
                    "I3: an admission, install or undo after a Stop cut into the change".into(),
                );
            }
        }
        let settled = self.change.settled(ATTEMPT);
        if let Some(outcome) = &settled {
            match &self.settled {
                Some(first) if first != outcome => {
                    return Err(format!(
                        "I4: the final verdict {first:?} became {outcome:?}"
                    ));
                }
                Some(_) => {}
                None => self.settled = Some(outcome.clone()),
            }
        }
        if self.installed_at.is_some_and(|undos| undos != self.undos) {
            return Err("I4: an undo after the install".into());
        }
        self.check_receipt(settled.as_ref())?;
        let held = self.rpc_held || self.custody.is_some();
        if held && !(self.in_flight && (self.change.is_open(ATTEMPT) || settled.is_some())) {
            return Err("I5: the verdict went while its claim was held".into());
        }
        if self
            .events
            .first()
            .is_some_and(|first| *first != Event::Applying)
        {
            return Err("I6: a terminal went out without applying".into());
        }
        if self.layout_dirty
            && matches!(&self.reply, Some(Reply::Ended(outcome)) if outcome.phase == ConfigChangePhase::Reverted)
        {
            return Err("I7: reverted without a proven restore".into());
        }
        if self.edge_before_terminal {
            return Err("rule 4: a Stopping edge went out before the owed terminal".into());
        }
        let inner = self.engine.inner.lock();
        if inner.projection(inner.state, inner.holding_step()) != inner.state {
            return Err(
                "N-6: an accepted Stop left the Stopping projection to a later section".into(),
            );
        }
        Ok(())
    }

    /// R1: a change that keeps no receipt leaves none; a kept receipt is pending
    /// while the verdict is open, holds the verdict once final, and never changes.
    fn check_receipt(&mut self, verdict: Option<&Terminal>) -> Result<(), String> {
        let now = self.change.receipts.lookup(&self.change_id, ATTEMPT);
        if !self.receipt {
            return match now {
                ChangeReceipt::NotFound => Ok(()),
                other => Err(format!("R1: a change without a receipt kept {other:?}")),
            };
        }
        if self.change.is_open(ATTEMPT) && now != ChangeReceipt::Pending {
            return Err(format!("R1: an open verdict's receipt read {now:?}"));
        }
        if let Some(terminal) = verdict {
            if now != kept(terminal) {
                return Err(format!("R1: the verdict {terminal:?} kept {now:?}"));
            }
        }
        match (&self.kept, &now) {
            (Some(first), now) if first != now => {
                Err(format!("R1: the receipt {first:?} became {now:?}"))
            }
            (None, ChangeReceipt::Settled { .. }) => {
                self.kept = Some(now);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn check_end(&self) -> Result<(), String> {
        let terminals = self.terminals();
        let applying = self.events.contains(&Event::Applying);
        if applying && terminals.len() != 1 {
            return Err(format!("I1: {} terminals after applying", terminals.len()));
        }
        // R2: after the last holder, the receipt is the one terminal published,
        // or the verdict a Stop decided before `applying`, or nothing.
        let receipt = self.change.receipts.lookup(&self.change_id, ATTEMPT);
        let expected = match (terminals.first(), &self.settled) {
            _ if !self.receipt => ChangeReceipt::NotFound,
            (Some(published), _) => kept(published),
            (None, Some(decided)) => kept(decided),
            (None, None) => ChangeReceipt::NotFound,
        };
        if receipt != expected {
            return Err(format!("R2: kept {receipt:?}, owed {expected:?}"));
        }
        match &self.reply {
            Some(Reply::Ended(outcome)) if applying && terminals[0] != outcome => {
                return Err(format!(
                    "I2: replied {outcome:?}, published {:?}",
                    terminals[0]
                ));
            }
            Some(Reply::Refused) if !self.events.is_empty() => {
                return Err("I2: a refused change published".into());
            }
            None => return Err("the change never replied".into()),
            Some(_) => {}
        }
        if self.in_flight || self.change.is_open(ATTEMPT) || self.change.settled(ATTEMPT).is_some()
        {
            return Err("I5: the verdict outlived every holder".into());
        }
        if self.stop_on_change() && !self.torn_down {
            return Err("a registration outlived the job: the Stop's teardown never ran".into());
        }
        Ok(())
    }

    fn outcome(&self) -> String {
        match &self.reply {
            Some(Reply::Ended(outcome)) => format!(
                "{:?}/{:?}: {} {}",
                self.kind,
                self.stop,
                outcome.phase.as_str(),
                outcome.reason.as_deref().unwrap_or("-")
            ),
            _ => format!("{:?}/{:?}: refused", self.kind, self.stop),
        }
    }
}

/// Every interleaving below `schedule`, each replayed from a fresh world.
fn explore(
    (kind, stop, receipt): (Kind, Option<Stop>, bool),
    schedule: &mut Vec<Move>,
    outcomes: &mut BTreeSet<String>,
) -> Result<usize, String> {
    let mut world = World::new(kind, stop, receipt);
    for (index, step) in schedule.iter().enumerate() {
        world.run(*step);
        world.check_step().map_err(|violation| {
            format!(
                "{violation}, {kind:?}/{stop:?} after {:?}",
                &schedule[..=index]
            )
        })?;
    }
    let moves = world.moves();
    if moves.is_empty() {
        world.check_end().map_err(|violation| {
            format!("{violation}, {kind:?}/{stop:?} at the end of {schedule:?}")
        })?;
        outcomes.insert(world.outcome());
        return Ok(1);
    }
    let mut schedules = 0;
    for step in moves {
        schedule.push(step);
        schedules += explore((kind, stop, receipt), schedule, outcomes)?;
        schedule.pop();
    }
    Ok(schedules)
}

/// B-P1: every interleaving of an Apply (rebuild or layout-only, with its
/// faults), one Stop, the claim's two holders and the Stop's teardown keeps
/// one truthful terminal. Each step calls the production ledger, verdict and
/// fence.
#[test]
fn every_order_keeps_one_truthful_terminal() {
    let mut outcomes = BTreeSet::new();
    let mut schedules = 0;
    for kind in [Kind::Full, Kind::Live] {
        for stop in [
            None,
            Some(Stop::OperatorOnChange),
            Some(Stop::OperatorOnOther),
            Some(Stop::ClientOnChange),
        ] {
            match explore((kind, stop, false), &mut Vec::new(), &mut outcomes) {
                Ok(explored) => schedules += explored,
                Err(violation) => panic!("{violation}"),
            }
        }
    }
    for reached in [
        "Live/Some(OperatorOnChange): rollback_failed stopped",
        "Live/Some(OperatorOnChange): applied -",
        "Live/Some(OperatorOnChange): refused",
        "Live/None: reverted write failed",
        "Live/None: rollback_failed composition layout undo refused",
        "Full/Some(OperatorOnChange): rollback_failed stopped",
        "Full/None: rollback_failed internal_error",
        "Full/Some(ClientOnChange): rollback_failed stopped",
        "Live/Some(ClientOnChange): rollback_failed stopped",
        "Live/Some(ClientOnChange): applied -",
    ] {
        assert!(
            outcomes.contains(reached),
            "never reached {reached}: {outcomes:?}"
        );
    }
    assert!(schedules >= 500, "only {schedules} schedules explored");
}

/// B-P1 with a kept receipt: in every interleaving the receipt is pending
/// while the verdict is open, equals the change's one terminal once it is
/// decided, never changes, and outlives the claim's last holder.
#[test]
fn every_order_keeps_the_receipt_equal_to_its_one_terminal() {
    let mut outcomes = BTreeSet::new();
    let mut schedules = 0;
    for kind in [Kind::Full, Kind::Live] {
        for stop in [
            None,
            Some(Stop::OperatorOnChange),
            Some(Stop::OperatorOnOther),
            Some(Stop::ClientOnChange),
        ] {
            match explore((kind, stop, true), &mut Vec::new(), &mut outcomes) {
                Ok(explored) => schedules += explored,
                Err(violation) => panic!("{violation}"),
            }
        }
    }
    assert!(schedules >= 500, "only {schedules} schedules explored");
}
