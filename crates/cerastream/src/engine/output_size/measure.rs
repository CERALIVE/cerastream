use super::{compute, needs_picture, reader, wire, Size, FALLBACK};
use crate::engine::{
    capture::{self, CaptureIntent},
    hardware::{platform_profile, resolve_video_codec},
    held_devices::{attachment_moved, releases_v4l2_node},
    lifecycle::{Launch, Pick},
    mic_routes::CaptureRelease,
    session::resolve_overrides,
    Engine,
};
use cerastream_core::graph::Resolution;
use cerastream_core::sources::{DiscoveredDevice, InputKind};
use cerastream_ipc::{
    messages::{PictureShape, StartParams},
    EngineError,
};
use cerastream_transport::ReconnectCancel;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

// Leave time to publish a refusal before the five-second wire deadline.
const WINDOW: Duration = Duration::from_millis(4850);
// The end of a window, kept for closing the camera.
pub(super) const CLOSE: Duration = Duration::from_millis(500);
pub(in crate::engine) const SLICE: Duration = Duration::from_millis(15);

pub(in crate::engine) struct Input {
    pub exact: Option<capture::orientation::ExactMode>,
    pub kind: InputKind,
    pub camera: Option<DiscoveredDevice>,
}

impl Engine {
    pub(in crate::engine) fn picture_input(
        &self,
        params: &StartParams,
        cameras: &[DiscoveredDevice],
    ) -> Result<Input, EngineError> {
        let intent = capture::capture_intent_from_pipeline(&params.pipeline)?;
        let mut requested = resolve_overrides(params)?;
        if let Some((_, kind)) = capture::network_leg(intent) {
            return Ok(Input {
                kind,
                camera: None,
                exact: None,
            });
        }
        if intent == CaptureIntent::TestPattern {
            return Err(EngineError::NoPictureToMatch);
        }
        let device =
            capture::orientation::selected(params, cameras).ok_or(EngineError::NoPictureToMatch)?;
        let exact =
            capture::orientation::configure(self.platform, params, Some(device), &mut requested)
                .map_err(|error| match error {
                    EngineError::SourceOrientationUnavailable
                        if params.orientation_owner.is_some() =>
                    {
                        capture::orientation::unavailable_mode(device)
                    }
                    other => other,
                })?;
        let build = capture::CaptureLegBuild {
            out_caps: "",
            intent,
            selected: Some(&device.id),
            overrides: &requested,
            plan: self.plan,
            video: resolve_video_codec(params.codec, platform_profile(self.platform))?,
            input_mode: capture::requested_capture_mode(params.input_mode)?,
        };
        let program = needs_picture(params) && self.inner.lock().rebuild.program_output();
        let source = build.for_output(device, program);
        let kind = crate::engine::held_devices::leg_input_kind(&source, device)?;
        if program && exact.is_none() && capture::orientation::media(&kind).is_some() {
            let (overrides, _) = source.per_device(device);
            let source = source.with(&overrides);
            let kind = crate::engine::held_devices::leg_input_kind(&source, device)?;
            return Ok(Input {
                exact: source.own_mode(device, &kind),
                kind,
                camera: Some(device.clone()),
            });
        }
        Ok(Input {
            exact: exact.or_else(|| capture::source_mode::listed_mode(device, &kind)),
            kind,
            camera: Some(device.clone()),
        })
    }

    pub(in crate::engine) fn lock_picture(
        &self,
        params: &mut StartParams,
        feed: Size,
    ) -> Result<(), EngineError> {
        let tier = match resolve_overrides(params)?.resolution {
            Some(tier) => Some(tier),
            None => self.source_default_resolution(params)?,
        };
        let size = compute(
            PictureShape::MatchFeed,
            tier.map_or(FALLBACK, Resolution::dims),
            Some(feed),
        )?;
        params.locked_size = Some(wire(size));
        self.lock_output(params)
    }

    // Called only under lifecycle, after idle handoff or the change's release
    // barrier. A failed close transfers the entire read to normal retirement.
    // The window opens at `since`: for a Start that is the request, so a slow
    // idle handoff shortens the read instead of delaying the refusal.
    pub(in crate::engine) async fn measure_released(
        &self,
        params: &mut StartParams,
        launch: Launch,
        since: Instant,
    ) -> Result<(), EngineError> {
        if !needs_picture(params) {
            return Ok(());
        }
        let input = self.picture_input(params, &self.start_cameras(None))?;
        if input
            .camera
            .as_ref()
            .is_some_and(|d| self.camera_held(d) || attachment_moved(d))
        {
            return Err(EngineError::NoPictureToMatch);
        }
        let probe = Probe::since(since);
        let feed = probe
            .run(self, input, || {
                let inner = self.inner.lock();
                inner
                    .current_record()
                    .is_some_and(|record| record.cause().is_some())
                    || inner
                        .attempt_owner
                        .as_ref()
                        .is_some_and(|owner| owner.cancelled.load(Ordering::Acquire))
            })
            .await;
        if !probe.released() {
            self.retire_failed_capture(probe.owner, launch);
        }
        self.lock_picture(params, feed?)
    }
}

pub(in crate::engine) struct Probe {
    pub owner: Arc<CaptureRelease>,
    cancel: Arc<ReconnectCancel>,
    end: Instant,
}

/// The short reader, a rejoining camera and the operator's pick of a layout's second one
/// must not race to open a device, nor to take the same place in the picture.
/// An unconfirmed close remains owned by this session, not by the Apply task.
#[derive(Default, Clone)]
pub(in crate::engine) struct InputSlot {
    opening: Arc<tokio::sync::RwLock<()>>,
    picked: Arc<AtomicBool>,
    /// The rejoin this copy belongs to leaves for a pick.
    leaving: Arc<AtomicBool>,
    retained: Arc<parking_lot::Mutex<Option<Arc<CaptureRelease>>>>,
}

/// A pick that waits for the slot. A rejoin leaves it while this lives.
pub(in crate::engine) struct PickedInput<'a>(&'a InputSlot);

impl PickedInput<'_> {
    /// The slot, once every rejoin has left it. A rejoin inside a native call leaves after it,
    /// so the wait ends at `until`, or when `give_up` says so.
    pub(in crate::engine) fn take(
        self,
        until: Instant,
        give_up: impl Fn() -> bool,
    ) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
        loop {
            if let Some(slot) = self.0.try_measure().filter(|_| self.0.released()) {
                return Some(slot);
            }
            if give_up() || Instant::now() >= until {
                return None;
            }
            std::thread::sleep(SLICE);
        }
    }
}

impl Drop for PickedInput<'_> {
    fn drop(&mut self) {
        self.0.picked.store(false, Ordering::Release);
    }
}

impl InputSlot {
    pub(in crate::engine) fn pick(&self) -> PickedInput<'_> {
        self.picked.store(true, Ordering::Release);
        PickedInput(self)
    }

    /// The slot as one rejoin sees it.
    pub(in crate::engine) fn for_rejoin(&self) -> Self {
        Self {
            leaving: Arc::default(),
            ..self.clone()
        }
    }

    /// Whether this rejoin has to leave the slot to a pick. Once it has to, it does, also
    /// when that pick gives up before the rejoin has closed its camera.
    pub(in crate::engine) fn picked(&self) -> bool {
        if self.picked.load(Ordering::Acquire) {
            self.leaving.store(true, Ordering::Release);
        }
        self.leaving.load(Ordering::Acquire)
    }

    pub(in crate::engine) fn try_measure(&self) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
        Arc::clone(&self.opening).try_write_owned().ok()
    }

    pub(in crate::engine) fn try_open(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        let guard = Arc::clone(&self.opening).try_read_owned().ok()?;
        self.released().then_some(guard)
    }

    // A close may finish after the request was refused. Check NULL only
    // outside the state lock, with the session still held by native custody.
    pub(in crate::engine) fn released(&self) -> bool {
        let mut held = self.retained.lock();
        if held
            .as_ref()
            .is_some_and(|owner| !owner.jobs_idle() || !owner.can_open())
        {
            return false;
        }
        *held = None;
        true
    }

    pub(in crate::engine) fn release(&self) -> bool {
        let retained = self.retained.lock().clone();
        retained.is_none_or(|owner| {
            owner.wait_jobs();
            owner.release_all()
        })
    }

    /// Test seam: block until the last reader has closed, `until` at most, then
    /// whether its camera may be opened again.
    #[cfg(test)]
    pub(in crate::engine) fn settle(&self, until: Instant) -> bool {
        let retained = self.retained.lock().clone();
        retained.is_none_or(|owner| owner.wait_jobs_until(until) && owner.settle(until))
    }

    pub(in crate::engine) async fn read(
        &self,
        engine: &Engine,
        input: Input,
        cancelled: impl Fn() -> bool,
    ) -> Result<Size, EngineError> {
        let probe = Probe::new();
        *self.retained.lock() = Some(Arc::clone(&probe.owner));
        let result = probe.run(engine, input, cancelled).await;
        self.released();
        result
    }
}

impl Probe {
    pub(in crate::engine) fn new() -> Self {
        Self::since(Instant::now())
    }

    fn since(start: Instant) -> Self {
        let end = start + WINDOW;
        let cancel = Arc::new(ReconnectCancel::default());
        Self {
            owner: Arc::new(CaptureRelease::building(end, Some(Arc::clone(&cancel)))),
            cancel,
            end,
        }
    }

    pub(in crate::engine) fn released(&self) -> bool {
        self.owner.jobs_idle() && self.owner.can_open()
    }

    pub(in crate::engine) async fn run(
        &self,
        engine: &Engine,
        input: Input,
        cancelled: impl Fn() -> bool,
    ) -> Result<Size, EngineError> {
        if cancelled() {
            return Err(EngineError::StartCancelled);
        }
        let plan = engine.plan;
        let owner = Arc::clone(&self.owner);
        let job = owner.hold_job();
        let mut work = tokio::task::spawn_blocking(move || {
            let _job = job;
            reader::read(plan, input, &owner)
        });
        loop {
            tokio::select! {
                result = &mut work => {
                    if cancelled() { return Err(EngineError::StartCancelled); }
                    return result.ok().and_then(Result::ok).filter(|_|self.released() && Instant::now()<self.end)
                        .ok_or(EngineError::NoPictureToMatch)
                }
                () = tokio::time::sleep_until((Instant::now()+SLICE).min(self.end).into()) => {
                    if cancelled() {
                        self.cancel.cancel();
                        return Err(EngineError::StartCancelled);
                    }
                    if Instant::now() >= self.end {
                        self.cancel.cancel();
                        return Err(EngineError::NoPictureToMatch);
                    }
                }
            }
        }
    }
}

impl Engine {
    /// libuvc hides its discovery row until after preview or a short read closes. A
    /// Start that leaves its camera to the engine, but must turn or measure that one's
    /// picture, holds it like a pick. A named camera is held from the request.
    pub(in crate::engine) fn keep_start_camera(&self, params: &StartParams) {
        if params.input_id.is_some()
            || !(needs_picture(params) || params.orientation_owner.is_some())
        {
            return;
        }
        let mut cameras = self.present_devices();
        cameras.retain(|d| d.kind == cerastream_core::sources::DeviceKind::Video);
        let input = self.picture_input(params, &cameras).ok();
        if let Some(row) = input
            .filter(|input| releases_v4l2_node(&input.kind))
            .and_then(|input| input.camera)
        {
            let pick = Pick {
                row,
                listed: true,
                closed: false,
            };
            self.inner.lock().start_picks.push(pick);
        }
    }
}
