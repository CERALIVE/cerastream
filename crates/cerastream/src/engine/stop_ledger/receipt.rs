//! Kept Apply terminals (`change-receipt`): what a receipt-keeping change ended
//! with, under its exact key, until its consumer acknowledges it.
//!
//! The verdict writes a receipt in the `inner` section that decides it, so a
//! receipt is as final as its verdict and is written once. It outlives the
//! change's claim and connection, its stream's Stop record and later streams;
//! only an acknowledgement retires it. The table is bounded by refusing the next
//! receipt-keeping change, never by dropping an unacknowledged receipt, and it
//! lives in memory only: another engine process answers `instance_mismatch`.

use cerastream_ipc::config_change::{CHANGE_RECEIPT_DUPLICATE, CHANGE_RECEIPT_KEY_REQUIRED};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{
    AckChangeReceiptResult, ChangeConfigParams, ChangeReceipt, ChangeReceiptKey,
};
use cerastream_ipc::start_attempt::StartAttemptId;

use super::verdict::Terminal;
use crate::engine::Engine;

/// Receipts kept at once, pending ones included.
pub(in crate::engine) const CAPACITY: usize = 32;

struct Receipt {
    stream: StartAttemptId,
    attempt: String,
    /// `None` while its change is undecided.
    terminal: Option<Terminal>,
}

impl Receipt {
    fn is(&self, stream: &StartAttemptId, attempt: &str) -> bool {
        self.stream == *stream && self.attempt == attempt
    }
}

#[derive(Default)]
pub(in crate::engine) struct Receipts(Vec<Receipt>);

impl Receipts {
    /// The claim section's check, before the change is admitted: whether it
    /// keeps a receipt. One that does names its exact key, reuses no kept key
    /// and fits; the verdict's admission reserves it.
    pub(in crate::engine) fn admission(
        &self,
        delta: &ChangeConfigParams,
    ) -> Result<bool, EngineError> {
        if !delta.receipt {
            return Ok(false);
        }
        let (Some(stream), Some(attempt)) = (&delta.stream_id, &delta.attempt_id) else {
            return Err(EngineError::ParamsInvalid(format!(
                "{CHANGE_RECEIPT_KEY_REQUIRED}: receipt requires stream_id and attempt_id"
            )));
        };
        if self.0.iter().any(|kept| kept.is(stream, attempt.as_str())) {
            return Err(EngineError::ParamsInvalid(format!(
                "{CHANGE_RECEIPT_DUPLICATE}: a receipt is already kept for attempt {}",
                attempt.as_str()
            )));
        }
        if self.0.len() >= CAPACITY {
            return Err(EngineError::ChangeReceiptCapacity);
        }
        Ok(true)
    }

    pub(super) fn reserve(&mut self, stream: &StartAttemptId, attempt: &str) {
        self.0.push(Receipt {
            stream: stream.clone(),
            attempt: attempt.to_owned(),
            terminal: None,
        });
    }

    /// The change's verdict went final: its undecided receipt takes it, once.
    pub(super) fn settle(&mut self, stream: &StartAttemptId, attempt: &str, terminal: &Terminal) {
        if let Some(receipt) = self
            .0
            .iter_mut()
            .find(|kept| kept.is(stream, attempt) && kept.terminal.is_none())
        {
            receipt.terminal = Some(terminal.clone());
        }
    }

    /// The change ended undecided before `applying`: it owes no terminal and
    /// keeps no receipt.
    pub(super) fn forget_undecided(&mut self, stream: &StartAttemptId, attempt: &str) {
        self.0
            .retain(|kept| !(kept.is(stream, attempt) && kept.terminal.is_none()));
    }

    pub(in crate::engine) fn lookup(
        &self,
        stream: &StartAttemptId,
        attempt: &str,
    ) -> ChangeReceipt {
        match self.0.iter().find(|kept| kept.is(stream, attempt)) {
            Some(Receipt {
                terminal: Some(terminal),
                ..
            }) => ChangeReceipt::Settled {
                locked_size: terminal.locked_size.clone(),
                phase: terminal.phase,
                reason: terminal.reason.clone(),
            },
            Some(_) => ChangeReceipt::Pending,
            None => ChangeReceipt::NotFound,
        }
    }

    /// Retire a settled receipt; a pending or absent one stays as it is.
    pub(in crate::engine) fn acknowledge(
        &mut self,
        stream: &StartAttemptId,
        attempt: &str,
    ) -> bool {
        let settled = self
            .0
            .iter()
            .position(|kept| kept.is(stream, attempt) && kept.terminal.is_some());
        settled.map(|index| self.0.swap_remove(index)).is_some()
    }
}

impl Engine {
    /// `get-change-receipt`: one short `inner` hold, in any stream state.
    pub(in crate::engine) fn change_receipt(&self, key: &ChangeReceiptKey) -> ChangeReceipt {
        if key.instance_id != cerastream_ipc::instance_id() {
            return ChangeReceipt::InstanceMismatch;
        }
        self.inner
            .lock()
            .stop_ledger
            .change
            .receipts
            .lookup(&key.stream_id, key.attempt_id.as_str())
    }

    /// `ack-change-receipt`: cleanup only, and nothing a Stop waits for.
    pub(in crate::engine) fn acknowledge_change_receipt(
        &self,
        key: &ChangeReceiptKey,
    ) -> AckChangeReceiptResult {
        let retired = key.instance_id == cerastream_ipc::instance_id()
            && self
                .inner
                .lock()
                .stop_ledger
                .change
                .receipts
                .acknowledge(&key.stream_id, key.attempt_id.as_str());
        AckChangeReceiptResult { retired }
    }
}
