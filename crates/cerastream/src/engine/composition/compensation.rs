//! What a failed live composition change left on the graph, and the one place
//! that turns it into the change's verdict. Only a graph never changed, or one
//! whose every touched link and property was proven put back, reads `reverted`
//! and keeps streaming; anything else ends the stream, unless a Stop's verdict
//! already owns the end.
use std::panic::AssertUnwindSafe;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::ConfigChangePhase;

use super::{CompositionProperty, LayoutWriter};
use crate::engine::stop_ledger::verdict::Terminal;
use crate::engine::{Engine, Inner};

/// What a failed change left on the live graph.
pub(in crate::engine) enum Restoration {
    /// Nothing on the graph was touched.
    NeverChanged,
    /// Every link and property touched was put back, each step proven.
    Restored,
    /// A write-back or relink failed, for this reason.
    NotRestored(String),
}

impl Restoration {
    /// The outcome of writing the old layout back.
    pub(in crate::engine) fn of_layout(written_back: Result<(), EngineError>) -> Self {
        match written_back {
            Ok(()) => Self::Restored,
            Err(error) => Self::NotRestored(format!("composition layout undo refused: {error}")),
        }
    }
}

/// A live change that failed: why, and what it left behind.
pub(in crate::engine) struct ChangeFailure {
    pub(in crate::engine) reason: String,
    pub(in crate::engine) restoration: Restoration,
}

impl ChangeFailure {
    /// `reverted`, decided in the caller's `inner` hold, for a graph never
    /// changed or proven restored (a verdict already final, a Stop's, stands);
    /// otherwise the failure itself, whose stream must end.
    pub(in crate::engine) fn revert(
        self,
        inner: &mut Inner,
        attempt: &str,
    ) -> Result<Terminal, Self> {
        match self.restoration {
            Restoration::NeverChanged | Restoration::Restored => {
                Ok(inner.stop_ledger.change.decide(
                    attempt,
                    Terminal {
                        locked_size: inner
                            .current_params
                            .as_ref()
                            .and_then(|p| p.locked_size.clone()),
                        phase: ConfigChangePhase::Reverted,
                        reason: Some(self.reason),
                    },
                ))
            }
            Restoration::NotRestored(_) => Err(self),
        }
    }

    /// Why the stream ends: the reason the graph was not put back.
    fn end_reason(self) -> String {
        match self.restoration {
            Restoration::NotRestored(why) => why,
            Restoration::NeverChanged | Restoration::Restored => self.reason,
        }
    }
}

/// A refusal before anything on the graph changed.
impl From<EngineError> for ChangeFailure {
    fn from(error: EngineError) -> Self {
        Self {
            reason: error.to_string(),
            restoration: Restoration::NeverChanged,
        }
    }
}

/// Write `properties` back. Every one is attempted, each setter's unwind is
/// caught, and the first refusal is returned: a partial write-back is never
/// reported as a restore.
pub(in crate::engine) fn write_back(
    writer: &LayoutWriter,
    properties: &[CompositionProperty],
) -> Result<(), EngineError> {
    let mut first = Ok(());
    for property in properties {
        let written = std::panic::catch_unwind(AssertUnwindSafe(|| writer.write(*property)))
            .unwrap_or_else(|_| Err(EngineError::Internal("compositor setter panicked".into())));
        if let Err(error) = written {
            cerastream_core::jlog!(Error, "composition layout undo refused: {error}");
            first = first.and(Err(error));
        }
    }
    first
}

impl Engine {
    /// The verdict of a failed live change, decided outside any `inner` hold of
    /// the caller: [`ChangeFailure::revert`] in a hold of its own, else the
    /// stream ends.
    pub(in crate::engine) fn settle_failure(
        &self,
        attempt: &str,
        failure: ChangeFailure,
    ) -> Terminal {
        let reverted = failure.revert(&mut self.inner.lock(), attempt);
        reverted.unwrap_or_else(|failure| self.end_unrestored(attempt, &failure.end_reason()))
    }
}
