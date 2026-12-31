//! The transactional HDMI-RX EDID profile switch behind `hdmirx.setEdidProfile`.
//!
//! Rewriting a receiver's EDID retrains the HDMI link, so the switch is a
//! teardown of whatever is being captured — which is why it is a TRANSACTION
//! rather than a property write:
//!
//! 1. refuse while any capture leg is live ([`Engine::capture_active`]);
//! 2. map the driver's own `-EBUSY` guard onto the SAME typed refusal, so a
//!    lost race reads identically to the pre-check and no errno reaches the wire;
//! 3. write, then read back and compare byte-for-byte;
//! 4. persist atomically ONLY once that compare passes;
//! 5. attempt to restore the persisted profile and report the write outcome;
//! 6. re-enumerate the device projection only after the link settles.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cerastream_core::sources::{probe_dv_timings, DiscoveredDevice, DvProbe};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{
    CaptureDeviceKind, EdidProfile, EdidSettleOutcome, SetEdidProfileParams, SetEdidProfileResult,
};

pub(crate) mod config;
pub(crate) mod writer;

use super::devices::device_capture_kind;
use super::Engine;
use config::EDID_CONFIG_PATH;
use writer::{profile_blob, EdidError, EdidWriter, V4l2EdidWriter};

/// Where the receiver lives when the registry has no HDMI-RX row to name — the
/// udev alias the shipped RK3588 image creates for the `rk_hdmirx` node.
const HDMIRX_FALLBACK_NODE: &str = "/dev/hdmirx";

/// How long HPD relock is waited for before the projection is re-read anyway.
/// A source re-drives the link within a second or two of an EDID change; past
/// this the honest answer is "nothing is on the wire", not "keep waiting".
const SETTLE_BOUND: Duration = Duration::from_millis(3_000);

/// Matches `sources::mode_barrier`'s `BARRIER_POLL` — the house cadence for a
/// bounded wait on a re-appearing capture fact.
const SETTLE_POLL: Duration = Duration::from_millis(50);

/// The typed refusal class both liveness paths answer with. A caller that races
/// its own `stop` must not be able to tell the pre-check from the kernel guard:
/// the remedy is identical, so the class is identical.
const CAPTURE_ACTIVE: &str = "capture-active";

fn capture_active_refusal(detail: &str) -> EngineError {
    EngineError::ParamsInvalid(format!(
        "{CAPTURE_ACTIVE}: {detail}; stop the stream and any preview, then retry"
    ))
}

/// The bookkeeping a committed switch produces, before the projection is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EdidApplied {
    pub(crate) profile: EdidProfile,
    pub(crate) previous: EdidProfile,
}

/// One attempt, over an injected hardware seam and an injected config path.
pub(crate) struct EdidTransaction<'a> {
    pub(crate) writer: &'a dyn EdidWriter,
    pub(crate) config_path: &'a Path,
}

impl EdidTransaction<'_> {
    pub(crate) fn apply(
        &self,
        requested: EdidProfile,
        capture_active: bool,
    ) -> Result<EdidApplied, EngineError> {
        if capture_active {
            return Err(capture_active_refusal(
                "the HDMI-RX EDID cannot be switched while a capture leg is live",
            ));
        }
        let previous = config::read_profile(self.config_path);

        if let Err(error) = self.writer.write(requested) {
            return Err(self.classify_write(error, "VIDIOC_S_EDID"));
        }

        let read_back = match self.writer.read_back() {
            Ok(bytes) => bytes,
            // The driver started streaming between the write and the read-back,
            // so the new bytes are on the receiver but unverified. Put the prior
            // profile back rather than leave an unproven advertisement standing.
            Err(EdidError::Busy) => {
                return Err(capture_active_refusal(&format!(
                    "VIDIOC_G_EDID was refused because the HDMI-RX driver is streaming, \
                     so the write could not be verified; {}",
                    self.restore(previous)
                )));
            }
            Err(EdidError::Io(detail)) => {
                return Err(EngineError::Internal(format!(
                    "edid-verify-failed: could not read the HDMI-RX EDID back ({detail}); {}",
                    self.restore(previous)
                )));
            }
        };

        if read_back != profile_blob(requested) {
            return Err(EngineError::Internal(format!(
                "edid-verify-failed: the HDMI-RX read back bytes that do not match profile \
                 '{}'; kept the persisted choice unchanged; {}",
                requested.as_str(),
                self.restore(previous)
            )));
        }

        if let Err(error) = config::write_profile(self.config_path, requested) {
            // Hardware and persisted state disagreeing is worse than not
            // switching at all: the next boot would re-assert the old profile
            // over a receiver already carrying the new one.
            return Err(EngineError::Internal(format!(
                "edid-persist-failed: cannot write {} ({error}); {}",
                self.config_path.display(),
                self.restore(previous)
            )));
        }

        Ok(EdidApplied {
            profile: requested,
            previous,
        })
    }

    fn classify_write(&self, error: EdidError, what: &str) -> EngineError {
        match error {
            EdidError::Busy => capture_active_refusal(&format!(
                "{what} was refused because the HDMI-RX driver is streaming"
            )),
            EdidError::Io(detail) => {
                EngineError::Internal(format!("edid-write-failed: {what} failed ({detail})"))
            }
        }
    }

    fn restore(&self, previous: EdidProfile) -> String {
        let outcome = if let Err(error) = self.writer.write(previous) {
            cerastream_core::jlog!(
                Error,
                "hdmirx: cannot restore EDID profile '{}' after a failed switch: {error:?}",
                previous.as_str()
            );
            "restore write failed; active profile unknown"
        } else {
            "restore write accepted; not verified"
        };
        format!("profile '{}': {outcome}", previous.as_str())
    }
}

/// Wait for HPD relock, or for the bound to elapse and the receiver to state
/// what it has. Either way the caller may then re-read the projection: it is
/// never the pre-switch mode list, because nothing is read until this returns.
///
/// `device_path` is `None` when the registry carries no HDMI-RX row at all —
/// there is then no receiver projection that could be stale, so waiting the
/// full bound would only add latency to every call on a board without one.
pub(crate) async fn settle(
    device_path: Option<&str>,
    probe: &(dyn Fn(&str) -> DvProbe + Sync),
    bound: Duration,
) -> EdidSettleOutcome {
    let Some(path) = device_path else {
        return EdidSettleOutcome::Unknown;
    };
    let deadline = tokio::time::Instant::now() + bound;
    loop {
        if matches!(probe(path), DvProbe::Locked(_)) {
            return EdidSettleOutcome::Relocked;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return match probe(path) {
                DvProbe::Locked(_) => EdidSettleOutcome::Relocked,
                DvProbe::NoSignal => EdidSettleOutcome::NoSignal,
                DvProbe::Unsupported => EdidSettleOutcome::Unknown,
            };
        }
        tokio::time::sleep_until(deadline.min(now + SETTLE_POLL)).await;
    }
}

fn hdmirx_device_path(devices: &[DiscoveredDevice]) -> Option<String> {
    devices
        .iter()
        .find(|device| device_capture_kind(device) == CaptureDeviceKind::Hdmi)
        .and_then(|device| device.path.clone())
}

impl Engine {
    /// `true` while anything at all is holding a capture device: a session in
    /// any non-idle state, and the idle preview leg, which opens capture
    /// hardware exactly as a streaming leg does.
    pub(crate) fn capture_active(&self) -> bool {
        {
            let inner = self.inner.lock();
            if inner.session.is_some()
                || inner.retiring.is_some()
                || inner.state != cerastream_ipc::messages::StreamState::Idle
            {
                return true;
            }
        }
        if self.preview_leg.held_device().is_some() {
            return true;
        }
        if !self.kept_capture.camera_pending() {
            return false;
        }
        // Without a receiver row the fallback alias can name a held node.
        let receiver = self
            .device_registry_guard()
            .list()
            .into_iter()
            .find(|device| device_capture_kind(device) == CaptureDeviceKind::Hdmi)
            .cloned();
        receiver.is_none_or(|device| self.camera_held(&device))
    }

    fn hdmirx_node(&self) -> Option<String> {
        let registry_path = {
            let registry = self.device_registry_guard();
            let devices: Vec<DiscoveredDevice> =
                registry.list().into_iter().cloned().collect::<Vec<_>>();
            hdmirx_device_path(&devices)
        };
        registry_path.or_else(|| {
            Path::new(HDMIRX_FALLBACK_NODE)
                .exists()
                .then(|| HDMIRX_FALLBACK_NODE.to_owned())
        })
    }

    pub(crate) async fn set_edid_profile_impl(
        &self,
        params: SetEdidProfileParams,
    ) -> Result<SetEdidProfileResult, EngineError> {
        let Some(node) = self.hdmirx_node() else {
            return Err(EngineError::ParamsInvalid(
                "hdmirx-unavailable: this device exposes no HDMI-RX receiver to write an EDID to"
                    .to_string(),
            ));
        };
        self.set_edid_profile_with(
            params,
            &V4l2EdidWriter::new(node.clone()),
            &PathBuf::from(EDID_CONFIG_PATH),
            &probe_dv_timings,
            SETTLE_BOUND,
        )
        .await
    }

    /// The whole method over injected collaborators, so every branch runs with
    /// no receiver, no `/dev` node and no `/data` partition present.
    pub(crate) async fn set_edid_profile_with(
        &self,
        params: SetEdidProfileParams,
        writer: &dyn EdidWriter,
        config_path: &Path,
        probe: &(dyn Fn(&str) -> DvProbe + Sync),
        bound: Duration,
    ) -> Result<SetEdidProfileResult, EngineError> {
        let applied = EdidTransaction {
            writer,
            config_path,
        }
        .apply(params.profile, self.capture_active())?;

        let node = self.hdmirx_node();
        let settle_outcome = settle(node.as_deref(), probe, bound).await;

        Ok(SetEdidProfileResult {
            profile: applied.profile,
            previous: applied.previous,
            applied: true,
            settle: settle_outcome,
            devices: self.list_devices_result().devices,
        })
    }
}
