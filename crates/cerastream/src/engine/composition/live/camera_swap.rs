//! A live change with a secondary camera swap (r18 B4.4). It stays under
//! `inner`, as at base: the verdict opens the hold, the swap says what it left
//! behind, and a layout it began to write is written back and decided in that
//! hold.
use cerastream_ipc::error::EngineError;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::ConfigChangePhase;

use super::super::compensation::{write_back, ChangeFailure, Restoration};
use super::{CompositionProperty, Install};
use crate::engine::stop_ledger::verdict::Terminal;
use crate::engine::{Engine, Session};

/// The swap's layout step, run by its commit once the new leg plays.
pub(super) type LayoutWrite<'a> = &'a mut dyn FnMut(&mut Session) -> Result<(), EngineError>;

impl Engine {
    pub(super) fn swap_secondary(
        &self,
        attempt: &str,
        forward: &[CompositionProperty],
        undo: &[CompositionProperty],
        install: Install,
        commit: impl FnOnce(&mut Session, LayoutWrite<'_>) -> Result<Vec<Event>, ChangeFailure>,
    ) -> Result<Terminal, ChangeFailure> {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        if !inner.stop_ledger.change.is_open(attempt) {
            return Err(EngineError::StartCancelled.into());
        }
        let session = inner.session.as_mut().ok_or(EngineError::NotStreaming)?;
        let mut wrote = false;
        let mut write = |session: &mut Session| {
            let composition = session
                .composition
                .as_mut()
                .ok_or(EngineError::NotStreaming)?;
            composition.check_properties_writable()?;
            wrote = true;
            let writer = composition.writer();
            forward
                .iter()
                .try_for_each(|property| writer.write(*property))
        };
        let failure = match commit(session, &mut write) {
            Ok(notices) => {
                let applied = Terminal {
                    phase: ConfigChangePhase::Applied,
                    reason: None,
                };
                if let Err(decided) = inner
                    .stop_ledger
                    .change
                    .reserve_install(attempt, applied.clone())
                {
                    return Ok(decided);
                }
                install.apply(inner);
                drop(guard);
                for notice in notices {
                    self.publish(notice);
                }
                return Ok(applied);
            }
            Err(failure) => failure,
        };
        // The old camera's link is as the commit left it; a layout it began to
        // write goes back now, and only a proven write-back counts as restored.
        let restoration = match failure.restoration {
            Restoration::NeverChanged | Restoration::Restored if wrote => Restoration::of_layout(
                session
                    .composition
                    .as_ref()
                    .ok_or(EngineError::NotStreaming)
                    .and_then(|composition| write_back(&composition.writer(), undo)),
            ),
            kept @ (Restoration::NeverChanged
            | Restoration::Restored
            | Restoration::NotRestored(_)) => kept,
        };
        let failure = ChangeFailure {
            reason: failure.reason,
            restoration,
        };
        if !wrote {
            return Err(failure);
        }
        // Decided before the hold ends: a Stop accepted after the write-back
        // finds this change settled (as before the split).
        failure.revert(inner, attempt)
    }
}
