//! Terminal deadlines must run even when supervision and the blocking pool cannot.

use std::sync::mpsc;
use std::thread;

use super::*;

impl Runner {
    pub(in crate::engine) fn deadline(
        &self,
        at: Instant,
        expire: impl FnOnce(&Engine) + Send + 'static,
    ) -> Option<mpsc::Sender<()>> {
        let (_, engine) = self.installed.get()?;
        let engine = engine.clone();
        let (cancel, receipt) = mpsc::channel();
        match thread::Builder::new()
            .name("stop-publication".into())
            .spawn(move || {
                if receipt.recv_timeout(at.saturating_duration_since(Instant::now()))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    if let Some(engine) = engine.upgrade() {
                        expire(&engine);
                    }
                }
            }) {
            Ok(_) => Some(cancel),
            Err(error) => {
                cerastream_core::jlog!(Error, "cannot start Stop publication timer: {error}");
                None
            }
        }
    }
}
