//! Native swap and compensation run outside `inner` with the old graph retained.

use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::ConfigChangePhase;

use super::super::compensation::{write_back, ChangeFailure, Restoration};
use super::{CompositionProperty, Install, LiveOwner};
use crate::engine::authority::CutIn;
use crate::engine::capture_rebind::{CameraEdits, PreparedSecondary};
use crate::engine::stop_ledger::verdict::{Terminal, REASON_INTERNAL_ERROR};
use crate::engine::Engine;

impl Engine {
    pub(super) fn swap_secondary(
        &self,
        attempt: &str,
        forward: &[CompositionProperty],
        undo: &[CompositionProperty],
        install: Install,
        swap: (PreparedSecondary, Option<LiveOwner<'_, '_>>),
    ) -> Result<Terminal, ChangeFailure> {
        let (secondary, owner) = swap;
        let (swap, writer) = {
            let inner = self.inner.lock();
            if !inner.stop_ledger.change.is_open(attempt) || inner.quarantined() {
                return Err(EngineError::StartCancelled.into());
            }
            let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
            let composition = session
                .composition
                .as_ref()
                .ok_or(EngineError::NotStreaming)?;
            (secondary.plan(session)?, composition.writer())
        };
        let live = swap.start(self)?;
        // The new camera's native registration now holds the graph for teardown.
        // Let the Stop runner take lifecycle without waiting for its first picture.
        drop(owner.and_then(|(_, lifecycle)| lifecycle.take()));
        let staged = live.swap(self, attempt)?;
        let applied = Terminal {
            locked_size: install.intended.locked_size.clone(),
            phase: ConfigChangePhase::Applied,
            reason: None,
        };
        let write = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            forward
                .iter()
                .try_for_each(|property| writer.write(*property))
        }));
        #[cfg(test)]
        super::layout_only::reach_layout_barrier(&writer, &super::layout_only::SWAP_WRITTEN_HELD);
        let failure = match write {
            Ok(Ok(())) => {
                let mut inner = self.inner.lock();
                let session = inner.session.as_ref();
                let switch = session.and_then(|session| staged.admit(session));
                if let Some(switch) = switch.filter(|_| !inner.quarantined()) {
                    match inner
                        .stop_ledger
                        .change
                        .reserve_install(attempt, applied.clone())
                    {
                        Ok(()) => {
                            let mut edits = CameraEdits::held_by(Some(&self.kept_capture));
                            let notices = staged.install(
                                switch,
                                inner.session.as_mut().expect("validated graph"),
                                &mut edits,
                            );
                            install.apply(self, &mut inner);
                            drop(inner);
                            #[cfg(test)]
                            super::layout_only::reach_layout_barrier(
                                &writer,
                                &super::layout_only::INSTALLED_HELD,
                            );
                            edits.run(Some(&self.kept_capture), Some((&self.inner, CutIn::Layout)));
                            for notice in notices {
                                self.publish(notice);
                            }
                            return Ok(applied);
                        }
                        Err(decided) => {
                            drop(inner);
                            staged.rollback(self);
                            return Ok(decided);
                        }
                    }
                }
                EngineError::StartCancelled.to_string()
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => REASON_INTERNAL_ERROR.into(),
        };
        let settled = self.inner.lock().stop_ledger.change.settled(attempt);
        if let Some(terminal) = settled {
            staged.rollback(self);
            return Ok(terminal);
        }
        let restoration = Restoration::of_layout(write_back(&writer, undo));
        let capture = staged.rollback(self);
        let restoration = if matches!(capture, Restoration::NotRestored(_)) {
            capture
        } else {
            restoration
        };
        ChangeFailure {
            reason: failure,
            restoration,
        }
        .revert(&mut self.inner.lock(), attempt)
    }
}
