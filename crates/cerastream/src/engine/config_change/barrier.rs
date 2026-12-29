//! The engine side of the re-enumeration barrier ([`super::mode_switch`]): whether a
//! change waits for its camera's node, which camera it waits for, and following that
//! camera to the node it comes back under.

use cerastream_core::sources::{
    BarrierOutcome, DeviceKind, DiscoveredDevice, InputKind, UsbIdentity,
};
use cerastream_ipc::messages::StartParams;

use super::mode_switch::{
    await_mode_switch_node, plan_mode_switch, usb_identity_of, ModeSwitchPlan,
};
use super::GATE_POLL;
use crate::engine::capture::{capture_intent_from_pipeline, network_leg, CaptureIntent};
use crate::engine::devices::CaptureFamily;
use crate::engine::Engine;

/// The camera a barrier waits for. Every unit of a model can share its `identity`, so
/// the input picked decides between them.
fn released_camera<'a>(
    cameras: &'a mut [DiscoveredDevice],
    identity: &UsbIdentity,
    input_id: Option<&str>,
) -> Option<&'a mut DiscoveredDevice> {
    cameras.iter_mut().find(|camera| {
        input_id.is_none_or(|id| id == camera.id)
            && usb_identity_of(camera).as_ref() == Some(identity)
    })
}

impl Engine {
    /// Bind the selected device while its discovery/held record still names it.
    pub(in crate::engine) fn capture_input_identity(
        &self,
        params: &StartParams,
    ) -> Option<UsbIdentity> {
        let intent = capture_intent_from_pipeline(&params.pipeline).ok()?;
        if matches!(intent, CaptureIntent::TestPattern) || network_leg(intent).is_some() {
            return None;
        }
        let (selected, held) = {
            let inner = self.inner.lock();
            let selected = params
                .input_id
                .clone()
                .or_else(|| inner.session.as_ref().map(|session| session.active.clone()))?;
            let held = inner.session.as_ref().and_then(|session| {
                session
                    .held_devices()
                    .into_iter()
                    .find(|device| device.id == selected)
            });
            (selected, held)
        };
        #[cfg(test)]
        {
            let barrier = self.identity_lookup_barrier.lock().take();
            if let Some((entered, resume)) = barrier {
                entered.send(()).expect("identity lookup observer");
                resume
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("resume lookup");
            }
        }
        let listed = || {
            let mut cameras = self.present_devices().into_iter();
            cameras.find(|camera| camera.id == selected)
        };
        let device = held.or_else(listed)?;
        usb_identity_of(&device)
    }

    /// The re-enumeration barrier this change needs, resolved against the LIVE
    /// session, or `None` when the ordinary teardown → rebuild path is safe.
    ///
    /// Returns the held destination's stable USB identity, including when its
    /// node has vanished from the registry. Wire omission/null is not ownership.
    pub(in crate::engine) fn pending_mode_barrier(
        &self,
        merged: &StartParams,
    ) -> Option<UsbIdentity> {
        #[cfg(test)]
        if let Some(io) = self.test_change_io.lock().as_ref() {
            let v4l2 = merged.pipeline == "usb_mjpeg";
            return io.barrier.clone().filter(|_| v4l2);
        }
        let mut devices = self.stream_devices(&[]);
        devices.retain(|device| device.kind == DeviceKind::Video);
        devices.sort_by(|left, right| left.id.cmp(&right.id));
        let input = self.picture_input(merged, &devices).ok()?;
        let device = input.camera?;
        let held = self.inner.lock().session.as_ref()?.held_devices();
        if !held.iter().any(|held| held.id == device.id) {
            return None;
        }
        let to = match input.kind {
            InputKind::UvcH264 { .. } => CaptureFamily::UvcH264,
            InputKind::UvcH265 { .. } => CaptureFamily::UvcH265,
            InputKind::Mjpeg { .. } => CaptureFamily::Mjpeg,
            InputKind::HdmiV4l2 { .. } | InputKind::Camlink { .. } => CaptureFamily::Raw,
            InputKind::RtmpLocalhost
            | InputKind::SrtIngest { .. }
            | InputKind::TestPattern { .. }
            | InputKind::Audio { .. } => return None,
        };
        // A held-device receipt proves libuvc ownership; both libuvc families
        // have the same release policy, independent of the outgoing wire mode.
        if plan_mode_switch(Some(CaptureFamily::UvcH264), Some(to))
            != ModeSwitchPlan::ReleaseThenBarrier
        {
            return None;
        }
        usb_identity_of(&device)
    }

    /// The camera is proven back at `node`, which can be another number than it left:
    /// what is built next, and the rollback target, follow it there. When that number is the
    /// ID of another camera, this one keeps its own ID: the two can have traded numbers.
    pub(super) fn follow_camera(
        &self,
        identity: &UsbIdentity,
        input_id: Option<&str>,
        node: String,
        previous: Option<&mut crate::engine::change_policy::KnownGoodTarget>,
    ) -> String {
        // Use discovery's node -> id owner; never alias the stale path.
        let mut fresh = DiscoveredDevice::new(DeviceKind::Video, "", Some(node), None);
        {
            let mut inner = self.inner.lock();
            let taken = inner.rebuild_cameras.iter().any(|c| c.id == fresh.id);
            if let Some(camera) = released_camera(&mut inner.rebuild_cameras, identity, input_id) {
                if taken {
                    fresh.id.clone_from(&camera.id);
                }
                camera.id.clone_from(&fresh.id);
                camera.path = fresh.path;
            }
            let intended = inner.intent.intended.as_ref();
            if input_id.is_some() && intended.and_then(|p| p.input_id.as_deref()) == input_id {
                inner.rebuild.followed = Some(fresh.id.clone());
            }
        }
        if let Some(previous) = previous {
            previous.relocate(identity, input_id, &fresh.id);
        }
        self.known_good
            .lock()
            .relocate_confirmed_input(identity, input_id, &fresh.id);
        fresh.id
    }

    pub(super) async fn await_change_barrier(
        &self,
        attempt: &str,
        identity: &UsbIdentity,
        input_id: Option<&str>,
    ) -> BarrierOutcome {
        #[cfg(test)]
        if let Some(io) = self.test_change_io.lock().as_ref() {
            return io.outcome.clone();
        }
        let port = released_camera(&mut self.inner.lock().rebuild_cameras, identity, input_id)
            .and_then(|camera| camera.physical_group_id.clone());
        let identity = identity.clone();
        let mut wait =
            tokio::task::spawn_blocking(move || await_mode_switch_node(&identity, port.as_deref()));
        loop {
            tokio::select! {
                outcome = &mut wait => return outcome.unwrap_or(BarrierOutcome::Timeout),
                () = tokio::time::sleep(GATE_POLL) => {
                    if !self.inner.lock().stop_ledger.change.is_open(attempt) {
                        // This task only polls sysfs and holds no capture.
                        return BarrierOutcome::Timeout;
                    }
                }
            }
        }
    }
}
