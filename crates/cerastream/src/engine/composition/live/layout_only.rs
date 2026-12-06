//! The layout-only live change (r18 B4.2): the forward setters run outside
//! `inner` under a permit of a job admitted on this exact graph, and the change
//! installs in one hold after its irrevocable point.
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::ConfigChangePhase;

use super::super::compensation::{ChangeFailure, Restoration};
use super::super::layout_admission::{op, JobCustody};
use super::super::LayoutWriter;
use super::{CompositionProperty, Install};
use crate::engine::authority::CutIn;
use crate::engine::config_change::ChangeClaim;
use crate::engine::stop_ledger::verdict::{Terminal, REASON_INTERNAL_ERROR};
use crate::engine::Engine;

/// Why a staged layout write did not install.
enum Failure {
    /// Its permit was refused: nothing was written.
    Refused(EngineError),
    /// A setter refused after the write began.
    Write(EngineError),
    /// The verdict was already final at the irrevocable point.
    Stopped(Terminal),
}

impl Engine {
    /// The layout-only change (r18 B4.2): the forward setters run outside
    /// `inner` under a permit of a job admitted on this exact graph, and the
    /// change installs in one hold after its irrevocable point.
    pub(super) fn write_layout(
        &self,
        attempt: &str,
        forward: &[CompositionProperty],
        undo: &[CompositionProperty],
        install: Install,
        claim: Option<&Arc<ChangeClaim>>,
    ) -> Result<Terminal, ChangeFailure> {
        // Declared before any guard, so it drops after every guard below.
        let custody;
        let (writer, pipeline) = {
            let inner = self.inner.lock();
            let session = inner.session.as_ref().ok_or(EngineError::NotStreaming)?;
            let composition = session
                .composition
                .as_ref()
                .ok_or_else(|| EngineError::ParamsInvalid("composition is not active".into()))?;
            composition.check_properties_writable()?;
            custody = self.admit_native(
                &inner,
                &session.pipeline,
                &session.native,
                CutIn::Layout,
                claim.cloned(),
            )?;
            (composition.writer(), session.pipeline.clone())
        };
        let applied = Terminal {
            phase: ConfigChangePhase::Applied,
            reason: None,
        };
        let staged = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<Terminal, Failure> {
            custody
                .next::<op::Layout>("composition-layout")
                .map_err(Failure::Refused)?
                .write(&writer, forward)
                .map_err(Failure::Write)?;
            let mut guard = self.inner.lock();
            let inner = &mut *guard;
            let live = inner.session.as_ref().is_some_and(|session| {
                session.pipeline == pipeline && session.composition.is_some()
            });
            if !live {
                return Err(Failure::Write(EngineError::NotStreaming));
            }
            inner
                .stop_ledger
                .change
                .reserve_install(attempt, applied.clone())
                .map_err(Failure::Stopped)?;
            install.apply(inner);
            Ok(applied)
        }));
        #[cfg(test)]
        if staged.as_ref().is_ok_and(Result::is_ok) {
            reach_installed(&writer);
        }
        match staged {
            Ok(Ok(terminal) | Err(Failure::Stopped(terminal))) => Ok(terminal),
            Ok(Err(Failure::Refused(refused))) => Err(refused.into()),
            Ok(Err(Failure::Write(error))) => {
                self.compensate(attempt, &custody, &writer, undo, error.to_string())
            }
            Err(_) => {
                cerastream_core::jlog!(Error, "composition layout write {attempt} panicked");
                self.compensate(
                    attempt,
                    &custody,
                    &writer,
                    undo,
                    REASON_INTERNAL_ERROR.into(),
                )
            }
        }
    }

    /// A forward write failed or unwound. A final verdict stands and nothing is
    /// undone; otherwise a fresh permit writes the old layout back, and the
    /// failure says whether that was proven.
    fn compensate(
        &self,
        attempt: &str,
        custody: &JobCustody,
        writer: &LayoutWriter,
        undo: &[CompositionProperty],
        reason: String,
    ) -> Result<Terminal, ChangeFailure> {
        let settled = self.inner.lock().stop_ledger.change.settled(attempt);
        if let Some(terminal) = settled {
            return Ok(terminal);
        }
        let written_back = custody
            .next::<op::Layout>("composition-undo")
            .and_then(|permit| permit.undo(writer, undo));
        Err(ChangeFailure {
            reason,
            restoration: Restoration::of_layout(written_back),
        })
    }
}

/// Test seam: hold a layout-only change once it installed, before its terminal
/// is announced, keyed by its compositor.
#[cfg(test)]
pub(in crate::engine) static INSTALLED_HELD: parking_lot::Mutex<
    Vec<(
        gstreamer::Element,
        crate::engine::internal_transition::RecoveryClearBarrier,
    )>,
> = parking_lot::Mutex::new(Vec::new());

#[cfg(test)]
fn reach_installed(writer: &LayoutWriter) {
    let held = {
        let mut held = INSTALLED_HELD.lock();
        held.iter()
            .position(|(element, _)| writer.is_for(element))
            .map(|index| held.remove(index).1)
    };
    if let Some((entered, resume)) = held {
        let _ = entered.send(());
        let _ = resume.recv_timeout(super::super::SEAM_RESUME);
    }
}
