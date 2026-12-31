use super::*;
use crate::engine::{
    capture::{self, orientation},
    held_devices::{beside, beside_closed, keep_name, Closed, SharedClosed},
    output_size,
    preview_leg::CaptureGeometryStore,
};
use cerastream_core::{graph::config_mapping, preview::leg_control::PreviewCapture};
use cerastream_ipc::messages::{CaptureDeviceKind, OrientationOwner, SourceOrientation};
use PreviewSourceFailure::{SourceOrientationUnavailable as Refused, SourceUnavailable};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdleKey {
    pub id: String,
    pub identity: Option<String>,
    pub(in crate::engine) kind: InputKind,
    pub(super) adjusted: Overrides,
    orientation: Option<SourceOrientation>,
    pub(super) exact: Option<orientation::ExactMode>,
    program: Option<(u32, u32)>,
}

pub(crate) struct IdlePlanner {
    pub(in crate::engine) kept: Arc<crate::engine::mic_routes::CaptureRelease>,
    pub registry: Arc<std::sync::Mutex<DeviceRegistry>>,
    pub platform: PlatformPlan,
    pub publisher: broadcast::Sender<PreviewEvent>,
    pub geometry: Arc<CaptureGeometryStore>,
    /// The cameras the last stream had open.
    pub closed: SharedClosed,
}

impl IdlePlanner {
    /// `id` as `list-devices` has it: the preview has `held` open, and has just `closed` others.
    pub(crate) fn resolve(
        &self,
        id: &str,
        frame: &PreviewCapture,
        held: Option<&DiscoveredDevice>,
        closed: &Closed,
        previous: Option<&IdleKey>,
    ) -> Result<(IdleKey, DiscoveredDevice), PreviewSourceFailure> {
        let cameras = capture_video_devices(
            &*self
                .registry
                .lock()
                .map_err(|_| PreviewSourceFailure::PipelineFailed)?,
        );
        let held: Vec<_> = held.into_iter().cloned().collect();
        let closed = self.closed.lock().recent_with(closed);
        let cameras = beside(cameras, &held, &[]);
        let mut cameras = beside_closed(cameras, &[], &closed, |_| false);
        keep_name(&mut cameras, id);
        let device = select_idle_device(&cameras, id)?;
        if self.kept.camera_limit()
            || self.kept.holds(&crate::engine::mic_routes::CameraKeys {
                ids: std::iter::once(device.id.clone())
                    .chain(device.path.clone())
                    .collect(),
                identity: cerastream_core::sources::stable_identity(device),
            })
        {
            return Err(PreviewSourceFailure::DeviceBusy);
        }
        if crate::engine::held_devices::attachment_moved(device) {
            return Err(SourceUnavailable);
        }
        let identity = orientation::identity(device);
        if previous.is_some_and(|key| key.id == id && key.identity != identity)
            && frame != &PreviewCapture::default()
        {
            return Err(SourceUnavailable);
        }
        let (saved, program) = self.geometry.snapshot();
        let key = resolve_key(
            device,
            self.platform,
            frame,
            saved,
            program,
            probe_deliverable_modes,
        )?;
        Ok((key, device.clone()))
    }

    pub(crate) fn open(
        &self,
        key: &IdleKey,
        device: &DiscoveredDevice,
        frame: &PreviewCapture,
        closed: &Closed,
    ) -> IdleBuildOutcome {
        // Releasing the old pipeline can take seconds. A replacement or mode
        // withdrawal during that wait must invalidate the earlier decision.
        let held = releases_v4l2_node(&key.kind).then_some(device);
        let device = match self.resolve(&key.id, frame, held, closed, Some(key)) {
            Ok((current, device)) if &current == key => device,
            Ok(_) => return IdleBuildOutcome::Failed(SourceUnavailable),
            Err(reason) => return IdleBuildOutcome::Failed(reason),
        };
        let plan = finish_plan(
            &device,
            self.platform,
            key.program,
            key.kind.clone(),
            key.adjusted.clone(),
            key.exact,
        );
        match plan {
            Ok((spec, kind)) => open_idle(&self.publisher, &device, spec, kind),
            Err(reason) => IdleBuildOutcome::Failed(reason),
        }
    }
}

pub(super) fn resolve_key(
    device: &DiscoveredDevice,
    platform: PlatformPlan,
    frame: &PreviewCapture,
    saved: Overrides,
    program: Option<(u32, u32)>,
    deliverable: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> Result<IdleKey, PreviewSourceFailure> {
    let parse = |s: &String| serde_json::Value::String(s.clone());
    let family: Option<CaptureDeviceKind> = frame
        .input_mode
        .as_ref()
        .map(|s| serde_json::from_value(parse(s)))
        .transpose()
        .map_err(|_| Refused)?;
    let mut direction: Option<SourceOrientation> = frame
        .source_orientation
        .as_ref()
        .map(|s| serde_json::from_value(parse(s)))
        .transpose()
        .map_err(|_| Refused)?;
    let mut request = if frame == &PreviewCapture::default() {
        saved
    } else {
        Overrides {
            resolution: frame
                .resolution
                .as_deref()
                .map(config_mapping::resolution_from_wire)
                .transpose()
                .map_err(|_| Refused)?,
            framerate: frame
                .framerate
                .map(config_mapping::framerate_from_wire)
                .transpose()
                .map_err(|_| Refused)?,
            ..Default::default()
        }
    };
    let mode = capture::requested_capture_mode(family).map_err(|_| Refused)?;
    let mut kind = capture::resolve_input_kind_in_mode(
        CaptureIntent::Auto,
        device,
        &request,
        VideoCodec::H264,
        mode,
    )
    .map_err(|_| SourceUnavailable)?;
    let identity = orientation::identity(device);
    let (exact, adjusted) =
        if let (Some(dir), Some(family)) = (direction, orientation::family(&kind)) {
            if !output_size::available(platform.kind) {
                return Err(Refused);
            }
            let owner = OrientationOwner {
                running: Vec::new(),
                opened: None,
                id: device.id.clone(),
                identity: identity.clone(),
                family,
                cleared: false,
                resolution: frame.resolution.clone(),
                framerate: frame.framerate,
            };
            request.camera = Some(
                orientation::preference(platform.kind, Some(device), &owner, Some(dir))
                    .map_err(|_| Refused)?,
            );
            let exact = orientation::resolve(device, orientation::media(&kind), &request)
                .map_err(|_| Refused)?
                .ok_or(Refused)?;
            // Warm reuse compares the opened mode, not the requested ceilings.
            kind = capture::resolve_input_kind_in_mode(
                CaptureIntent::Auto,
                device,
                &Overrides::default(),
                VideoCodec::H264,
                mode,
            )
            .map_err(|_| Refused)?;
            (Some(exact), Overrides::default())
        } else {
            direction = None;
            (
                None,
                idle_geometry(device, &mut kind, &request, deliverable),
            )
        };
    Ok(IdleKey {
        id: device.id.clone(),
        identity,
        kind,
        adjusted,
        orientation: direction,
        exact,
        program,
    })
}
