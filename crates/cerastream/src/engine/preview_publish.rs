//! Preview appsink publishers and the standalone idle-preview pipeline builder,
//! extracted from the preview concern (E5, no behavior change).
//!
//! Pumps encoded access units (and fMP4 segments) from a preview appsink onto the
//! shared preview bus, and builds/plays the on-demand idle-preview pipeline off a
//! selected capture device. The director in [`super::preview_leg`] injects this
//! builder and consumes its [`IdleBuildOutcome`].

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use cerastream_core::graph::properties::CheckedPropertyExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tokio::sync::broadcast;

use cerastream_core::graph::{Overrides, VideoCodec};
use cerastream_core::preview::{
    build_idle_preview_spec, mse_mime_from_init, mse_muxer_spec, AccessUnit, CodecConfig,
    Fmp4Segmenter, Fmp4Unit, IdleMseMuxer, IdlePreviewPipeline, IdlePreviewSpec, PlayOutcome,
    PreviewEvent, PreviewLeg, PreviewSourceFailure,
};
use cerastream_core::sources::usb_attachment::UsbAttachment;
use cerastream_core::sources::{
    probe_deliverable_modes, DeliverableModes, DeviceRegistry, DiscoveredDevice, InputKind,
    SourceSpec,
};
#[cfg(test)]
use cerastream_hal::HardwareKind;

use super::capture::{resolve::sysfs_root, CaptureIntent};
use super::devices::capture_video_devices;
use super::held_devices::{moved_route, releases_v4l2_node};
use super::platform_plan::PlatformPlan;
use super::preview_encode::{preview_capability, preview_size, resolve_preview_at};
use super::preview_leg::{describe_geometry, IdleBuildOutcome};
use super::probe::resolve_leg_decoder;

/// The bounded window `build_idle_preview_pipeline` watches for an async capture
/// open error (V4L2 `EBUSY`) before declaring the pipeline PLAYING.
const IDLE_PLAY_PROBE: Duration = Duration::from_millis(1500);

/// The framerate assumed when a source negotiates none: the historical fixed
/// 30 fps synthetic step.
const MSE_FALLBACK_FPS: (u64, u64) = (30, 1);

/// µs of synthetic media time per access unit pushed at the MSE muxer: `1e6 ×
/// den / num` of the source's own rate, so synthetic media time tracks wall clock
/// and `mp4mux`'s media-time `fragment-duration` stops being a frame COUNT. A
/// source that negotiates no usable framerate keeps the historical 30 fps step.
/// (Why the timeline is synthetic at all: docs/agents/idle-preview-post-probe-errors-framerate-aware-fmp4-fragment.md "IDLE PREVIEW".)
fn mse_frame_step_us(framerate: Option<gst::Fraction>) -> u64 {
    let (num, den) = framerate
        .map(|f| (i64::from(f.numer()), i64::from(f.denom())))
        .filter(|(num, den)| *num > 0 && *den > 0)
        .map_or(MSE_FALLBACK_FPS, |(num, den)| (num as u64, den as u64));
    (((1_000_000 * den) + num / 2) / num).max(1)
}

/// The framerate the source negotiated, if it declared one.
fn framerate_from_caps(caps: &gst::CapsRef) -> Option<gst::Fraction> {
    caps.structure(0)?.get::<gst::Fraction>("framerate").ok()
}

/// Broadcast a preview [`PreviewEvent::Au`] only when a subscriber exists,
/// reporting whether the per-frame payload copy was taken. Safe because
/// `broadcast::send` already drops the AU with zero receivers, so eliding the
/// copy in that case changes nothing a subscriber observes — it just avoids a
/// wasted per-frame `Vec<u8>` on the common "streaming, no preview watcher"
/// path. A free fn so the copy decision is testable without a live pipeline.
fn publish_preview_au(
    publisher: &broadcast::Sender<PreviewEvent>,
    keyframe: bool,
    pts_us: i64,
    payload: &[u8],
) -> bool {
    if publisher.receiver_count() == 0 {
        return false;
    }
    let _ = publisher.send(PreviewEvent::Au(AccessUnit::new(
        keyframe,
        pts_us,
        payload.to_vec(),
    )));
    true
}

/// Pump the preview leg's H.264 appsink onto the shared preview bus: each buffer
/// becomes a [`PreviewEvent::Au`] carrying its keyframe flag (a non-`DELTA_UNIT`
/// buffer is a keyframe) and µs PTS. A send with no subscribers is dropped
/// (leaky preview semantics) — never an error on the streaming thread. When
/// `mse_src` is set (idle preview), the SAME Annex-B access unit is also pushed
/// into the standalone MSE muxer's `appsrc` so an MSE-tier client is served fMP4.
pub(crate) fn attach_preview_publisher(
    sink: &gst_app::AppSink,
    publisher: broadcast::Sender<PreviewEvent>,
    mse_src: Option<gst_app::AppSrc>,
) -> Result<(), cerastream_core::graph::GraphError> {
    attach_preview_publisher_with_mse_slot(sink, publisher, Arc::new(Mutex::new(mse_src)))
}

fn attach_preview_publisher_with_mse_slot(
    sink: &gst_app::AppSink,
    publisher: broadcast::Sender<PreviewEvent>,
    mse_slot: Arc<Mutex<Option<gst_app::AppSrc>>>,
) -> Result<(), cerastream_core::graph::GraphError> {
    // A monotonic synthetic timeline for the MSE muxer: the idle decode PTS can
    // be absent or non-monotonic (mppjpegdec "cannot generate pts"), and mp4mux's
    // aggregator stalls on out-of-order timestamps. Clean synthetic PTS keep the
    // fMP4 sample durations sane; a preview does not need frame-accurate timing.
    // Its step is latched off the first sample's caps (`mse_frame_step_us`), so
    // it runs at the source's real rate — 0 means "not latched yet".
    let mse_frame = std::sync::atomic::AtomicU64::new(0);
    let mse_step_us = std::sync::atomic::AtomicU64::new(0);
    sink.set_property_checked("emit-signals", false)?;
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer() {
                    let mse_src = mse_slot.lock().clone();
                    // No consumer (no MSE muxer leg and no WS subscriber): skip the
                    // readable map + per-frame copy entirely — nothing would receive it.
                    if mse_src.is_none() && publisher.receiver_count() == 0 {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let pts_us = buffer
                        .pts()
                        .map(|t| i64::try_from(t.useconds()).unwrap_or(i64::MAX))
                        .unwrap_or(0);
                    if let Ok(map) = buffer.map_readable() {
                        if keyframe && publisher.receiver_count() != 0 {
                            if let Some(config) = sample.caps().and_then(|caps| {
                                let s = caps.structure(0)?;
                                let width = u32::try_from(s.get::<i32>("width").ok()?).ok()?;
                                let height = u32::try_from(s.get::<i32>("height").ok()?).ok()?;
                                CodecConfig::webcodecs_from_keyframe(map.as_slice(), width, height)
                            }) {
                                let _ = publisher.send(PreviewEvent::Config(config));
                            }
                        }
                        publish_preview_au(&publisher, keyframe, pts_us, map.as_slice());
                        // Demand may attach the muxer in the middle of a GOP.
                        if let Some(src) = mse_src.filter(|_| {
                            keyframe || mse_frame.load(std::sync::atomic::Ordering::Relaxed) != 0
                        }) {
                            let step = match mse_step_us.load(std::sync::atomic::Ordering::Relaxed)
                            {
                                0 => {
                                    let rate = sample.caps().and_then(framerate_from_caps);
                                    let step = mse_frame_step_us(rate);
                                    mse_step_us.store(step, std::sync::atomic::Ordering::Relaxed);
                                    step
                                }
                                step => step,
                            };
                            let n = mse_frame.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let ts = gst::ClockTime::from_useconds(n * step);
                            let mut mbuf = gst::Buffer::from_mut_slice(map.as_slice().to_vec());
                            if let Some(b) = mbuf.get_mut() {
                                b.set_pts(ts);
                                b.set_dts(ts);
                                b.set_duration(gst::ClockTime::from_useconds(step));
                            }
                            let _ = src.push_buffer(mbuf);
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok(())
}

/// Pump the idle preview's fragmented-MP4 appsink onto the shared bus for MSE
/// consumers: the muxed byte stream is split into its init segment (emitted as a
/// [`CodecConfig::Mse`] so the browser opens its `SourceBuffer`) and its media
/// segments (emitted as [`PreviewEvent::MseSegment`]). The [`Fmp4Segmenter`] holds
/// partial boxes across appsink samples, so a fragment split across buffers is
/// only forwarded once whole.
fn attach_mse_preview_publisher(
    sink: &gst_app::AppSink,
    publisher: broadcast::Sender<PreviewEvent>,
    init_slot: Option<Arc<Mutex<Option<CodecConfig>>>>,
) -> Result<(), cerastream_core::graph::GraphError> {
    let segmenter = std::sync::Mutex::new((Fmp4Segmenter::default(), None));
    sink.set_property_checked("emit-signals", false)?;
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(buffer) = sample.buffer() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(map) = buffer.map_readable() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(mut state) = segmenter.lock() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let (seg, init) = &mut *state;
                for unit in seg.push(map.as_slice()) {
                    match unit {
                        Fmp4Unit::Init(init_segment) => {
                            let Some(mime) = mse_mime_from_init(&init_segment) else {
                                continue;
                            };
                            let config = CodecConfig::Mse { mime, init_segment };
                            // Preserve the one-shot init for fixed-size consumers.
                            if let Some(slot) = &init_slot {
                                *slot.lock() = Some(config.clone());
                            }
                            let _ = publisher.send(PreviewEvent::Config(config.clone()));
                            *init = Some(config);
                        }
                        Fmp4Unit::Segment(bytes) => {
                            // Keep the init with its muxer. A new viewer or a
                            // lagged viewer can join without replaying stale state.
                            if let Some(config) = init.as_ref() {
                                let _ = publisher.send(PreviewEvent::Config(config.clone()));
                            }
                            let _ = publisher.send(PreviewEvent::MseSegment(bytes));
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok(())
}

/// Stand up the standalone MSE muxer for a preview `publisher` and wire its fMP4
/// appsink onto the shared bus, returning the muxer plus its `appsrc`. The caller
/// feeds Annex-B access units into the `appsrc` and owns the returned muxer's
/// lifetime. Best-effort: a muxer build failure returns `None`, leaving WebCodecs
/// preview fully working (MSE clients just see no video).
fn start_mse_muxer(
    publisher: &broadcast::Sender<PreviewEvent>,
    init_slot: Option<Arc<Mutex<Option<CodecConfig>>>>,
) -> Option<(IdleMseMuxer, gst_app::AppSrc)> {
    let muxer = IdleMseMuxer::start(&mse_muxer_spec()).ok()?;
    if let Some(mse_sink) = muxer.sink() {
        attach_mse_preview_publisher(&mse_sink, publisher.clone(), init_slot).ok()?;
    }
    let src = muxer.src();
    Some((muxer, src))
}

/// Attach the preview publisher for an ACTIVE (streaming) session's program-tap
/// `leg`. MSE is deferred until an MSE consumer requests it; once requested the
/// muxer and its one-shot init survive rejoins until this session ends.
pub(crate) fn attach_session_preview_publisher(
    leg: &mut PreviewLeg,
    publisher: broadcast::Sender<PreviewEvent>,
    init_slot: Arc<Mutex<Option<CodecConfig>>>,
) -> Result<(), cerastream_core::graph::GraphError> {
    let mse_slot = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&mse_slot);
    let mse_publisher = publisher.clone();
    leg.set_mse_factory(Box::new(move || {
        let (muxer, src) = start_mse_muxer(&mse_publisher, Some(init_slot))?;
        *slot.lock() = Some(src);
        Some(muxer)
    }));
    attach_preview_publisher_with_mse_slot(leg.sink(), publisher, mse_slot)
}

/// Select the applied capture device by id from the discovered set — NEVER the
/// first discovered device (Todo 10 item 1: applied-source selection). An id
/// matching no device is [`PreviewSourceFailure::SourceUnavailable`].
pub(crate) fn select_idle_device<'a>(
    devices: &'a [DiscoveredDevice],
    input_id: &str,
) -> Result<&'a DiscoveredDevice, PreviewSourceFailure> {
    devices
        .iter()
        .find(|d| d.id == input_id)
        .ok_or(PreviewSourceFailure::SourceUnavailable)
}

/// Build, publisher-attach, and start a standalone idle-preview pipeline (Todo 58)
/// off the capture device whose id is the applied `input_id` — NEVER the first
/// discovered device (Todo 10 item 1: applied-source selection). An unknown id or a
/// vanished device is [`PreviewSourceFailure::SourceUnavailable`]; a device held
/// elsewhere is [`PreviewSourceFailure::DeviceBusy`]; any other build/PLAYING error
/// is [`PreviewSourceFailure::PipelineFailed`] — the connecting client sees a typed
/// failure frame, never a silent first-device fallback.
mod request;
pub(super) use request::{IdleKey, IdlePlanner};

#[cfg(test)]
pub(crate) fn build_idle_preview_pipeline(
    registry: &std::sync::Mutex<DeviceRegistry>,
    plan: PlatformPlan,
    publisher: &broadcast::Sender<PreviewEvent>,
    input_id: &str,
    geometry: &Overrides,
    program: Option<(u32, u32)>,
) -> IdleBuildOutcome {
    let devices = match registry.lock() {
        Ok(guard) => capture_video_devices(&guard),
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let device = match select_idle_device(&devices, input_id) {
        Ok(device) => device,
        Err(failure) => return IdleBuildOutcome::Failed(failure),
    };
    let (spec, held_kind) =
        match plan_idle_preview_with(device, plan, geometry, program, probe_deliverable_modes) {
            Ok(plan) => plan,
            Err(failure) => return IdleBuildOutcome::Failed(failure),
        };
    // A verified camera that has left its attachment is not opened through its old
    // route, which names nothing now or another unit: discovery lists it again.
    open_idle(publisher, device, spec, held_kind)
}

fn open_idle(
    publisher: &broadcast::Sender<PreviewEvent>,
    device: &DiscoveredDevice,
    spec: cerastream_core::graph::GraphSpec,
    held_kind: InputKind,
) -> IdleBuildOutcome {
    // A node is whichever camera has its number now, also while this one is still plugged in.
    let anothers_node = !releases_v4l2_node(&held_kind)
        && device.usb_attachment.is_some()
        && UsbAttachment::for_node(&sysfs_root(), device) != device.usb_attachment;
    if moved_route(&spec, device).is_some() || anothers_node {
        return IdleBuildOutcome::Failed(PreviewSourceFailure::SourceUnavailable);
    }
    let mut pipeline = match IdlePreviewPipeline::realize(&spec) {
        Ok(pipeline) => pipeline,
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let Some(sink) = pipeline.sink() else {
        return IdleBuildOutcome::CleanupRequired(pipeline, PreviewSourceFailure::PipelineFailed);
    };
    // Stand up the sidecar MSE muxer so an MSE-tier client is served fMP4; the
    // idle pipeline owns its lifetime (torn down together).
    // No slot: the idle pipeline is rebuilt on every activation, so it always
    // publishes a fresh init and has nothing to replay.
    let mse_src = start_mse_muxer(publisher, None).map(|(muxer, src)| {
        pipeline.set_mse_muxer(muxer);
        src
    });
    if let Err(error) = attach_preview_publisher(&sink, publisher.clone(), mse_src) {
        cerastream_core::jlog!(Error, "idle preview publisher refused: {error}");
        return IdleBuildOutcome::CleanupRequired(pipeline, PreviewSourceFailure::PipelineFailed);
    }
    // Recorded only once the pipeline is actually PLAYING: a device we failed to
    // open is not a device we hold, and vouching for it would keep a genuinely
    // absent camera listed (`engine::held_devices`).
    let held = releases_v4l2_node(&held_kind).then(|| Box::new(device.clone()));
    play_and_watch(pipeline, publisher, held)
}

/// Present the shared resolver with scalar modes from individual structures.
/// Never borrow a rate from another size to fill in a width list.
pub(super) fn idle_camera(
    device: &DiscoveredDevice,
    deliverable: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> DiscoveredDevice {
    use cerastream_core::sources::DvProbe;

    let camera = spelled_out(device);
    let modes = super::devices::current_modes(&camera, |_| DvProbe::Unsupported, deliverable);
    camera.with_caps_entries(modes)
}

/// `device` with single rates for a range of them, and one mode for each width of a list.
pub(super) fn spelled_out(device: &DiscoveredDevice) -> DiscoveredDevice {
    device
        .clone()
        .with_caps_entries(expanded_entries(device, false))
}

/// Exact camera filters can also use range endpoints. Never round those to nearby presets.
pub(super) fn expanded_entries(
    device: &DiscoveredDevice,
    keep_bounds: bool,
) -> Vec<cerastream_core::sources::CapsEntry> {
    use super::capture::source_mode::{rate_value, FRAMERATES_DESCENDING};

    let mut entries = Vec::with_capacity(device.caps_entries.len());
    for (index, mut entry) in device.caps_entries.iter().cloned().enumerate() {
        if let Some(detail) = device.caps_details.get(&index) {
            if let (true, [min, max]) = (detail.rate_range, entry.framerates.as_slice()) {
                let bounds = rate_value(min)..=rate_value(max);
                if !keep_bounds {
                    entry.framerates.clear();
                }
                let presets = FRAMERATES_DESCENDING
                    .iter()
                    .map(|fps| fps.fraction())
                    .filter(|rate| bounds.contains(&rate_value(rate)))
                    .map(str::to_owned);
                entry.framerates.extend(presets);
            }
            if !detail.widths.is_empty() {
                for &width in &detail.widths {
                    entry.width = Some(width);
                    entries.push(entry.clone());
                }
                continue;
            }
        }
        entries.push(entry);
    }
    entries
}

/// A saved hint can belong to a different camera. Only constrain axes the
/// operator set, and let the device negotiate if no preset fits the ceilings.
fn idle_geometry(
    device: &DiscoveredDevice,
    kind: &mut InputKind,
    saved: &Overrides,
    deliverable: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> Overrides {
    use super::capture::source_mode::{rate_value, resolve_source_mode, SourceModeClass};
    use cerastream_core::graph::{Framerate, Resolution};
    if device.caps_entries.is_empty() || (saved.resolution.is_none() && saved.framerate.is_none()) {
        return saved.clone();
    }
    let (media, resolution, framerate) = match kind {
        InputKind::UvcH264 {
            resolution,
            framerate,
            ..
        } => ("video/x-h264", resolution, framerate),
        InputKind::UvcH265 {
            resolution,
            framerate,
            ..
        } => ("video/x-h265", resolution, framerate),
        InputKind::Mjpeg {
            resolution,
            framerate,
            ..
        } => ("image/jpeg", resolution, framerate),
        _ => return saved.clone(),
    };
    let camera = idle_camera(device, deliverable);
    // An omitted axis is free. A rate-only hint can match a smaller mode
    // even when the largest mode would force a slower rate.
    let offers = |hint: &Overrides| {
        camera.caps_entries.iter().any(|entry| {
            entry.media_type == media
                && hint
                    .resolution
                    .is_none_or(|size| entry.width.zip(entry.height) == Some(size.dims()))
                && hint.framerate.is_none_or(|fps| {
                    entry
                        .framerates
                        .iter()
                        .any(|rate| rate_value(rate) == rate_value(fps.fraction()))
                })
        })
    };
    if offers(saved) {
        return saved.clone();
    }
    let ceilings = Overrides {
        resolution: saved.resolution.or(Some(Resolution::P2160)),
        framerate: saved.framerate.or(Some(Framerate::F60)),
        ..Default::default()
    };
    let mode = resolve_source_mode(&camera, media, &ceilings);
    let mut adjusted = Overrides {
        resolution: saved.resolution.map(|_| mode.resolution),
        framerate: saved.framerate.map(|_| mode.framerate),
        ..Default::default()
    };
    if mode.class == SourceModeClass::Unusable || !offers(&adjusted) {
        adjusted = Overrides::default();
    }
    *resolution = adjusted.resolution;
    *framerate = adjusted.framerate;
    adjusted
}

/// Resolve the idle preview's capture kind and assemble its pipeline spec —
/// everything up to (but not including) GStreamer realization, so the geometry
/// the spec actually carries is assertable without hardware.
///
/// `geometry` is the operator's configured capture resolution/framerate. It MUST
/// reach the spec: an empty override set emits no capsfilter at all, `libuvch264src`
/// then negotiates against an unconstrained downstream, and the camera runs at its
/// MAXIMUM mode. That is the whole defect this seam exists to keep fixed — the
/// resolved `InputKind` being right is not sufficient, the capsfilter is what the
/// element actually negotiates against.
#[cfg(test)]
fn plan_idle_preview(
    device: &DiscoveredDevice,
    plan: PlatformPlan,
    geometry: &Overrides,
) -> Result<
    (
        cerastream_core::graph::GraphSpec,
        cerastream_core::sources::InputKind,
    ),
    PreviewSourceFailure,
> {
    plan_idle_preview_with(device, plan, geometry, None, probe_deliverable_modes)
}

#[cfg(test)]
fn plan_idle_preview_with(
    device: &DiscoveredDevice,
    plan: PlatformPlan,
    geometry: &Overrides,
    program: Option<(u32, u32)>,
    deliverable: impl Fn(&DiscoveredDevice) -> DeliverableModes,
) -> Result<(cerastream_core::graph::GraphSpec, InputKind), PreviewSourceFailure> {
    let key = request::resolve_key(
        device,
        plan,
        &Default::default(),
        geometry.clone(),
        program,
        deliverable,
    )?;
    finish_plan(device, plan, program, key.kind, key.adjusted, key.exact)
}

fn finish_plan(
    device: &DiscoveredDevice,
    plan: PlatformPlan,
    program: Option<(u32, u32)>,
    kind: InputKind,
    adjusted: Overrides,
    exact: Option<super::capture::orientation::ExactMode>,
) -> Result<(cerastream_core::graph::GraphSpec, InputKind), PreviewSourceFailure> {
    let decoder =
        resolve_leg_decoder(&kind, plan.kind).map_err(|_| PreviewSourceFailure::PipelineFailed)?;
    cerastream_core::jlog!(
        Info,
        "idle preview on {}: capture geometry {}",
        device.id,
        exact.map_or_else(
            || describe_geometry(&adjusted),
            |mode| format!("{}x{}@{}", mode.size.0, mode.size.1, mode.fps())
        )
    );
    let source = SourceSpec::build_camera(kind.clone(), exact);
    let (width, height) = preview_size(program);
    let resolution = resolve_preview_at(
        preview_capability(plan.kind),
        cerastream_ipc::messages::PreviewEncodeMode::Hardware,
        IdlePreviewSpec::default().key_int_max,
        (width, height),
    );
    let hardware = resolution.is_hardware();
    let encode = resolution.encode.map_err(|refusal| {
        cerastream_core::jlog!(
            Warning,
            "idle preview unavailable: hardware preview encoder refused ({refusal:?}); \
             it is never replaced by software"
        );
        PreviewSourceFailure::PipelineFailed
    })?;
    // After the refusal, so a refused hardware encoder is still journaled.
    if plan.sealed() && !hardware {
        return Err(PreviewSourceFailure::PipelineFailed);
    }
    let options = IdlePreviewSpec {
        encode,
        width,
        height,
        ..IdlePreviewSpec::default()
    };
    let graph = build_idle_preview_spec(&source, decoder.as_deref(), &options);
    if plan.sealed() {
        cerastream_core::graph::audit_rk3588_graph(&graph)
            .map_err(|_| PreviewSourceFailure::PipelineFailed)?;
    }
    Ok((graph, kind))
}

/// Classify a pipeline bus error into the typed preview failure CeraUI switches
/// on — the same split [`IdlePreviewPipeline::play_bounded`] makes for errors
/// posted DURING its probe, applied to errors posted after it.
fn failure_from_bus_error(err: &gst::message::Error) -> PreviewSourceFailure {
    if err.error().kind::<gst::ResourceError>() == Some(gst::ResourceError::Busy) {
        PreviewSourceFailure::DeviceBusy
    } else {
        PreviewSourceFailure::PipelineFailed
    }
}

/// Run the bounded PLAYING probe and, once it says the pipeline is up, keep
/// watching the bus: `play_bounded` classifies only its own window, so a capture
/// that opened and then died used to leave the client on a feed that just stopped.
fn play_and_watch(
    pipeline: IdlePreviewPipeline,
    publisher: &broadcast::Sender<PreviewEvent>,
    held: Option<Box<DiscoveredDevice>>,
) -> IdleBuildOutcome {
    match pipeline.play_bounded(IDLE_PLAY_PROBE) {
        PlayOutcome::Playing => {
            watch_post_probe_errors(&pipeline, publisher.clone());
            IdleBuildOutcome::Built(pipeline, held)
        }
        PlayOutcome::Busy => {
            IdleBuildOutcome::CleanupRequired(pipeline, PreviewSourceFailure::DeviceBusy)
        }
        PlayOutcome::Failed => {
            IdleBuildOutcome::CleanupRequired(pipeline, PreviewSourceFailure::PipelineFailed)
        }
    }
}

/// Log and republish every error the running idle pipeline posts as a typed
/// preview failure. A sync handler rather than a bus-watch thread because the
/// idle pipeline is rebuilt on every consumer connect/disconnect and this dies
/// with the bus; `Pass` leaves the message queued exactly as before.
fn watch_post_probe_errors(
    pipeline: &IdlePreviewPipeline,
    publisher: broadcast::Sender<PreviewEvent>,
) {
    let Some(bus) = pipeline.pipeline().bus() else {
        return;
    };
    bus.set_sync_handler(move |_, msg| {
        if let gst::MessageView::Error(err) = msg.view() {
            let failure = failure_from_bus_error(err);
            cerastream_core::jlog!(
                Error,
                "idle preview error after PLAYING ({}): {} ({:?})",
                failure.as_str(),
                err.error(),
                err.debug()
            );
            let _ = publisher.send(PreviewEvent::SourceFailed(failure));
        }
        gst::BusSyncReply::Pass
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_testkit::skip;

    #[test]
    fn failed_play_returns_the_realized_graph_to_the_director_for_cleanup() {
        use cerastream_core::graph::{ElementSpec, GraphSpec, Role};
        // Given a real source that cannot open its deliberately absent input.
        gst::init().expect("GStreamer");
        let mut spec = GraphSpec::new();
        let source = spec.push(ElementSpec::new("filesrc").prop("location", "/dev/null/absent"));
        let sink = spec.push(ElementSpec::new("appsink").named("appsink", Role::ProgramSink));
        spec.link(source, sink);
        let pipeline = IdlePreviewPipeline::realize(&spec).expect("pipeline");
        let weak = pipeline.pipeline().downgrade();
        let (publisher, _) = broadcast::channel(8);
        // When the production builder's PLAYING probe reports that error.
        let outcome = play_and_watch(pipeline, &publisher, None);
        // Then the director, not an implicit Drop, still owns release acknowledgement.
        let IdleBuildOutcome::CleanupRequired(pipeline, PreviewSourceFailure::PipelineFailed) =
            outcome
        else {
            panic!("failed PLAYING must return the graph for owned cleanup");
        };
        assert!(weak.upgrade().is_some());
        assert!(pipeline.stop_bounded(Duration::from_secs(3)));
        drop(pipeline);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn session_without_mse_demand_creates_no_muxer_over_twenty_cycles() {
        use cerastream_core::graph::{ElementSpec, GraphSpec, RealizedGraph, Role};
        use cerastream_core::preview::{splice_preview, PreviewLegSpec};
        // Given real preview legs, with no MSE consumer (or any consumer).
        gst::init().expect("GStreamer");
        let mut created = 0;
        let mut retained = Vec::new();
        // When twenty sessions attach and release their publishers.
        for cycle in 1..=20 {
            let mut spec = GraphSpec::new();
            let source = spec.push(ElementSpec::new("videotestsrc"));
            let encoder = spec.push(ElementSpec::new("x264enc").named("venc", Role::Encoder));
            spec.link(source, encoder);
            splice_preview(&mut spec, &PreviewLegSpec::default()).expect("preview spec");
            let graph = RealizedGraph::realize(&spec).expect("real preview graph");
            let mut leg = PreviewLeg::from_pipeline(graph.pipeline()).expect("preview leg");
            let (publisher, _) = broadcast::channel(8);
            attach_session_preview_publisher(&mut leg, publisher, Arc::new(Mutex::new(None)))
                .expect("publisher");
            if let Some(muxer) = leg.mse_muxer() {
                created += 1;
                retained.push(muxer.src().parent().expect("muxer pipeline").downgrade());
            }
            leg.enable_mse();
            let muxer = leg.mse_muxer().expect("MSE demand creates a muxer");
            let weak = muxer.src().parent().expect("muxer pipeline").downgrade();
            for _ in 0..20 {
                leg.enable_mse();
                assert_eq!(
                    leg.mse_muxer().expect("same muxer").src().parent(),
                    weak.upgrade()
                );
            }
            retained.push(weak);
            drop(leg);
            drop(graph);
            let alive = retained
                .iter()
                .filter(|weak| weak.upgrade().is_some())
                .count();
            eprintln!("C1 cycle={cycle} created={created} retained={alive}");
            assert_eq!(alive, 0, "released session muxers must finalize");
        }
        // Then no unnecessary muxer was ever created, not just eventually freed.
        assert_eq!(
            created, 0,
            "sessions without MSE demand must not create mp4mux"
        );
    }

    use cerastream_core::graph::{Framerate, Resolution};
    use cerastream_core::sources::{CapsEntry, CapsSummary};
    use cerastream_ipc::messages::{
        BalancerAlgorithm, BitrateConfig as IpcBitrate, SrtConfig, StartParams,
    };

    use crate::engine::preview_leg::CaptureGeometryStore;
    use crate::engine::session::resolve_overrides;

    /// A dual-rung H.264 camera: the 4K rung is what an unconstrained
    /// `libuvch264src` picks, the 720p rung is what a 720p operator configured.
    fn h264_camera() -> DiscoveredDevice {
        DiscoveredDevice::video("camera", "/dev/video1").with_caps(CapsSummary::from_entries(&[
            CapsEntry::new("video/x-h264")
                .dims(3840, 2160)
                .framerate("30/1"),
            CapsEntry::new("video/x-h264")
                .dims(1280, 720)
                .framerate("30/1"),
        ]))
    }

    /// The capsfilter caps string directly downstream of the capture source, or
    /// `None` when the plan emitted no constraint at all. This — NOT the resolved
    /// `InputKind` — is what `libuvch264src` negotiates against.
    fn capture_constraint(spec: &cerastream_core::graph::GraphSpec) -> Option<String> {
        let source = spec
            .elements
            .iter()
            .position(|e| e.factory == "libuvch264src")?;
        let next = spec.links.iter().find(|l| l.from == source).map(|l| l.to)?;
        let element = spec.elements.get(next)?;
        (element.factory == "capsfilter")
            .then(|| element.prop_value("caps").map(str::to_string))
            .flatten()
    }

    fn mjpeg_constraint(advertised: &str, rate: Framerate) -> String {
        gst::init().expect("GStreamer");
        let caps = advertised.parse::<gst::Caps>().expect("camera caps");
        let camera = DiscoveredDevice::video("camera", "/dev/video1").with_probed_caps(&caps);
        let saved = Overrides {
            resolution: Some(Resolution::P2160),
            framerate: Some(rate),
            ..Default::default()
        };
        let (spec, _) =
            plan_idle_preview(&camera, PlatformPlan::new(HardwareKind::Generic), &saved)
                .expect("MJPEG preview");
        let source = spec
            .elements
            .iter()
            .position(|e| e.factory == "v4l2src")
            .unwrap();
        let link = spec.links.iter().find(|link| link.from == source).unwrap();
        let filter = &spec.elements[link.to];
        assert_eq!(filter.factory, "capsfilter");
        let request = filter.prop_value("caps").expect("MJPEG constraint");
        assert!(
            request.parse::<gst::Caps>().unwrap().is_subset(&caps),
            "{request}"
        );
        request.to_owned()
    }

    #[test]
    fn idle_preview_width_list_never_borrows_a_smaller_modes_rate() {
        assert_eq!(
            mjpeg_constraint(
                "image/jpeg,width=(int){4096,3840},height=2160,framerate=30/1;\
                 image/jpeg,width=1280,height=720,framerate=60/1",
                Framerate::F60,
            ),
            "image/jpeg,width=3840,height=2160,framerate=30/1"
        );
    }

    #[test]
    fn idle_preview_preserves_a_rate_inside_a_fraction_range() {
        assert_eq!(
            mjpeg_constraint(
                "image/jpeg,width=3840,height=2160,framerate=(fraction)[25/1,60/1]",
                Framerate::F30,
            ),
            "image/jpeg,width=3840,height=2160,framerate=30/1"
        );
    }

    #[test]
    fn idle_preview_excludes_unstreamable_osmo_rates() {
        use cerastream_core::sources::PlatformHints;
        gst::init().expect("GStreamer");
        let offered = CapsEntry::new("video/x-h264")
            .dims(3840, 2160)
            .framerate("30/1");
        let camera = DiscoveredDevice::video("DJI Osmo Pocket 3", "/dev/video1")
            .with_hints(PlatformHints {
                vendor_id: Some("2ca3".into()),
                product_id: Some("0023".into()),
                ..Default::default()
            })
            .with_caps_entries(vec![offered
                .clone()
                .framerate("60/1")
                .framerate("50/1")
                .framerate("48/1")]);
        let saved = Overrides {
            resolution: Some(Resolution::P2160),
            framerate: Some(Framerate::F60),
            ..Default::default()
        };
        let (spec, _) = plan_idle_preview_with(
            &camera,
            PlatformPlan::new(HardwareKind::Generic),
            &saved,
            None,
            |_| DeliverableModes::accepted(&["video/x-h264"], vec![offered.clone()]),
        )
        .expect("Osmo preview");
        assert_eq!(
            capture_constraint(&spec).as_deref(),
            Some("video/x-h264,width=3840,height=2160,framerate=30/1")
        );
    }

    /// The board-observed defect, at the layer that actually failed: an idle
    /// preview built for a 720p operator emitted NO capsfilter, so the camera ran
    /// at 3840x2160. Asserting the resolved `InputKind` is not enough — that was
    /// already correct while the hardware still negotiated 4K.
    #[test]
    fn idle_preview_constrains_capture_to_the_configured_geometry() {
        let _ = gst::init();
        let configured = Overrides {
            resolution: Some(Resolution::P720),
            framerate: Some(Framerate::F30),
            ..Default::default()
        };

        let (spec, _) = plan_idle_preview(
            &h264_camera(),
            PlatformPlan::new(HardwareKind::Generic),
            &configured,
        )
        .expect("H.264 camera plans");

        let caps = capture_constraint(&spec)
            .expect("a configured geometry MUST emit a capsfilter on the capture source");
        assert!(
            caps.contains("width=1280") && caps.contains("height=720"),
            "capture constrained to the configured 720p, got {caps}"
        );
        assert!(
            caps.contains("framerate=30/1"),
            "capture constrained to the configured 30 fps, got {caps}"
        );
    }

    #[test]
    fn idle_preview_steps_down_to_an_offered_camera_mode() {
        gst::init().expect("GStreamer");
        let saved = Overrides {
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F60),
            ..Default::default()
        };
        let camera = DiscoveredDevice::video("camera", "/dev/video1").with_caps_entries(vec![
            CapsEntry::new("image/jpeg")
                .dims(1920, 1080)
                .framerate("60/1"),
            CapsEntry::new("video/x-h264")
                .dims(1280, 720)
                .framerate("30/1"),
        ]);
        let (spec, _) =
            plan_idle_preview(&camera, PlatformPlan::new(HardwareKind::Generic), &saved)
                .expect("idle camera plans");
        assert_eq!(
            capture_constraint(&spec).as_deref(),
            Some("video/x-h264,width=1280,height=720,framerate=30/1")
        );
    }

    #[test]
    fn idle_preview_keeps_an_offered_rate_without_picking_a_size() {
        gst::init().expect("GStreamer");
        let saved = Overrides {
            framerate: Some(Framerate::F60),
            ..Default::default()
        };
        let camera = DiscoveredDevice::video("camera", "/dev/video1").with_caps_entries(vec![
            CapsEntry::new("video/x-h264")
                .dims(3840, 2160)
                .framerate("30/1"),
            CapsEntry::new("video/x-h264")
                .dims(1920, 1080)
                .framerate("60/1"),
        ]);
        let (spec, _) =
            plan_idle_preview(&camera, PlatformPlan::new(HardwareKind::Generic), &saved)
                .expect("idle camera plans");
        assert_eq!(
            capture_constraint(&spec).as_deref(),
            Some("video/x-h264,framerate=60/1")
        );
    }

    /// The honest fallback: with nothing ever configured the engine still leaves
    /// mode selection to the device. This pins the boundary so the fix above can
    /// never be "achieved" by hard-coding a preview resolution.
    #[test]
    fn idle_preview_without_configuration_leaves_the_device_to_choose() {
        let _ = gst::init();
        let (spec, _) = plan_idle_preview(
            &h264_camera(),
            PlatformPlan::new(HardwareKind::Generic),
            &Overrides::default(),
        )
        .expect("H.264 camera plans");
        assert_eq!(capture_constraint(&spec), None);
    }

    /// RK3588's hardware preview encoder is not installed on this host. The idle
    /// preview must fail typed rather than encode in software, even with the
    /// override that lets a software graph past the RK3588 audit.
    #[test]
    fn idle_preview_never_encodes_in_software_after_a_hardware_refusal() {
        const CHILD: &str = "CERASTREAM_TEST_IDLE_PREVIEW_HARDWARE_REFUSAL";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().expect("test exe"))
                .args([
                    "--exact",
                    "engine::preview_publish::tests::idle_preview_never_encodes_in_software_after_a_hardware_refusal",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("CERASTREAM_ALLOW_SOFTWARE_PIXEL", "1")
                .output()
                .expect("run the refusal child");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            // A mistyped name would filter the child down to zero tests and pass.
            assert!(
                String::from_utf8_lossy(&output.stdout).contains(" 1 passed"),
                "{stderr}"
            );
            return;
        }
        let _ = gst::init();
        assert!(gst::ElementFactory::find("mpph264enc").is_none());
        // A raw Cam Link-style dongle needs no decoder, so only the encoder decides.
        let raw = DiscoveredDevice::video("Cam Link 4K", "/dev/video3")
            .with_caps(CapsSummary::from_entries(&[CapsEntry::new("video/x-raw")
                .dims(1920, 1080)
                .framerate("30/1")]))
            .with_hints(cerastream_core::sources::PlatformHints {
                driver: Some("uvcvideo".into()),
                vendor_id: Some("0fd9".into()),
                product_id: Some("0066".into()),
                ..Default::default()
            });
        let planned = plan_idle_preview(
            &raw,
            PlatformPlan::new(HardwareKind::Rk3588),
            &Overrides::default(),
        );
        assert!(
            matches!(planned, Err(PreviewSourceFailure::PipelineFailed)),
            "{:?}",
            planned.map(|(spec, _)| cerastream_core::graph::render_launch_string(&spec))
        );
    }

    /// The whole chain the operator's setting travels, minus GStreamer: the wire
    /// `StartParams` resolve exactly as `build_session` resolves them, the store
    /// records them exactly as `build_session` records them, and what comes back
    /// out constrains the idle capture. The prior attempt at this fix passed its
    /// unit test while the board still negotiated 4K because it asserted only the
    /// middle of this chain.
    #[test]
    fn a_configured_start_leaves_the_idle_preview_following_720p() {
        let _ = gst::init();
        let params = StartParams {
            source_orientation: None,
            orientation_owner: None,
            format_owner: None,
            locked_size: None,
            picture_shape: None,
            pipeline: "libuvch264".to_string(),
            srt: SrtConfig {
                host: "127.0.0.1".to_string(),
                port: 5000,
                streamid: None,
                latency_ms: 2000,
                latency_max_ms: None,
                reduced_packet_size: None,
                fec: None,
                receiver_supports_fec: false,
            },
            bitrate: IpcBitrate {
                min_bitrate: 500,
                max_bitrate: 4500,
                balancer: BalancerAlgorithm::Adaptive,
            },
            input_id: Some("/dev/video1".to_string()),
            codec: None,
            resolution: Some("1280x720".to_string()),
            framerate: Some(30.0),
            audio: None,
            video_passthrough: None,
            input_mode: None,
            composition: None,
            failover_rate_policy: None,
        };
        let store = CaptureGeometryStore::in_memory();

        store.record(&resolve_overrides(&params).expect("720p30 is realizable"));

        let (spec, _) = plan_idle_preview(
            &h264_camera(),
            PlatformPlan::new(HardwareKind::Generic),
            &store.current(),
        )
        .expect("H.264 camera plans");
        let caps =
            capture_constraint(&spec).expect("the configured geometry reaches the capsfilter");
        assert!(
            caps.contains("width=1280") && caps.contains("height=720"),
            "idle capture follows the configured 720p, got {caps}"
        );
    }

    /// The geometry outlives the session it came from — that is the point. A stop
    /// must not drop the operator back to camera-maximum previews.
    #[test]
    fn recorded_geometry_survives_the_session_it_was_resolved_for() {
        let store = CaptureGeometryStore::in_memory();
        store.record(&Overrides {
            resolution: Some(Resolution::P720),
            framerate: Some(Framerate::F30),
            ..Default::default()
        });
        assert_eq!(store.current().resolution, Some(Resolution::P720));
    }

    #[test]
    fn geometry_description_separates_unconfigured_from_configured() {
        assert_eq!(
            describe_geometry(&Overrides::default()),
            "device default (none configured yet)"
        );
        assert_eq!(
            describe_geometry(&Overrides {
                resolution: Some(Resolution::P720),
                framerate: Some(Framerate::F30),
                ..Default::default()
            }),
            "1280x720@30"
        );
    }

    #[test]
    fn publish_preview_au_skips_copy_without_subscriber() {
        let (publisher, rx) = broadcast::channel(8);
        drop(rx);
        let copied = publish_preview_au(&publisher, true, 1_000, &[0xAB; 4096]);
        assert!(
            !copied,
            "no subscriber: the per-frame payload copy is skipped"
        );
    }

    #[tokio::test]
    async fn publish_preview_au_delivers_byte_identical_to_subscriber() {
        let (publisher, mut rx) = broadcast::channel(8);
        let payload = [0x11u8, 0x22, 0x33, 0x44, 0x55];
        let copied = publish_preview_au(&publisher, true, 4_242, &payload);
        assert!(copied, "a live subscriber: the AU is built and sent");
        match rx.recv().await.expect("AU delivered") {
            PreviewEvent::Au(au) => {
                assert!(au.keyframe);
                assert_eq!(au.pts_us, 4_242);
                assert_eq!(au.data, payload, "payload delivered byte-identical");
            }
            other => panic!("expected an Au event, got {other:?}"),
        }
    }

    #[test]
    fn preview_au_copies_scale_with_subscriber_presence() {
        const FRAMES: usize = 1_000;
        let (publisher, rx) = broadcast::channel(FRAMES + 8);
        drop(rx);
        let no_sub: usize = (0..FRAMES)
            .filter(|_| publish_preview_au(&publisher, false, 0, &[0u8; 1024]))
            .count();
        assert_eq!(
            no_sub, 0,
            "0 subscribers ⇒ 0 per-frame copies over {FRAMES}"
        );

        let _keep = publisher.subscribe();
        let with_sub: usize = (0..FRAMES)
            .filter(|_| publish_preview_au(&publisher, false, 0, &[0u8; 1024]))
            .count();
        assert_eq!(
            with_sub, FRAMES,
            "1 subscriber ⇒ 1 copy per frame (unchanged)"
        );
    }

    /// `mp4mux`'s `fragment-duration` in the standalone MSE muxer
    /// ([`mse_muxer_spec`]), in µs. The muxer closes a fragment on MEDIA time, so
    /// this is the media-time budget one fragment holds; production code only ever
    /// needs the per-unit step, so it is pinned against the spec here instead.
    const MSE_FRAGMENT_DURATION_US: u64 = 250_000;

    /// Wall-clock milliseconds a source at `num/den` fps waits for one fMP4
    /// fragment to close: `mp4mux` closes on MEDIA time, so a fragment holds
    /// `MSE_FRAGMENT_DURATION_US / step` access units, and each of those units
    /// takes `den/num` seconds to actually arrive off a real camera.
    fn fragment_wall_clock_ms(num: i32, den: i32) -> f64 {
        let step = mse_frame_step_us(Some(gst::Fraction::new(num, den))) as f64;
        let units_per_fragment = MSE_FRAGMENT_DURATION_US as f64 / step;
        units_per_fragment * 1000.0 * f64::from(den) / f64::from(num)
    }

    /// A fragment must take the same WALL-CLOCK time to close at any source rate.
    /// With a fixed 30 fps synthetic step, `fragment-duration=250` degenerated
    /// into a frame COUNT (7.5 units, always), so a 60 fps source closed a
    /// fragment in ~125 ms and a 30 fps source paid ~250 ms for the same picture.
    #[test]
    fn mse_fragment_wall_clock_span_is_framerate_independent() {
        let at30 = fragment_wall_clock_ms(30, 1);
        let at60 = fragment_wall_clock_ms(60, 1);
        let at5994 = fragment_wall_clock_ms(60_000, 1001);

        assert!(
            (at30 - at60).abs() <= 5.0,
            "30 fps waits {at30:.1} ms for a fragment but 60 fps waits {at60:.1} ms — \
             the boundary is still a frame COUNT, not a wall-clock duration"
        );
        for (label, span) in [("30fps", at30), ("60fps", at60), ("59.94fps", at5994)] {
            assert!(
                (span - 250.0).abs() <= 5.0,
                "{label}: fragment closes after {span:.1} ms wall clock, expected ~250 ms"
            );
        }
    }

    /// A source that negotiates no framerate keeps the historical 30 fps step, so
    /// the fix can only ever improve on the previous behavior, never break it.
    #[test]
    fn mse_frame_step_falls_back_to_thirty_fps_when_no_framerate_is_negotiated() {
        assert_eq!(mse_frame_step_us(None), 33_333);
        assert_eq!(mse_frame_step_us(Some(gst::Fraction::new(0, 1))), 33_333);
    }

    /// The engine's media-time budget must equal what the core muxer spec really
    /// configures on `mp4mux` — the two live in different crates and would
    /// otherwise drift silently, making every span above wrong.
    #[test]
    fn mse_fragment_duration_matches_the_muxer_spec() {
        let spec = mse_muxer_spec();
        let mux = spec
            .elements
            .iter()
            .find(|e| e.factory == "mp4mux")
            .expect("the MSE muxer spec has an mp4mux");
        let configured: u64 = mux
            .prop_value("fragment-duration")
            .expect("mp4mux carries fragment-duration")
            .parse()
            .expect("fragment-duration is a number of milliseconds");
        assert_eq!(configured * 1_000, MSE_FRAGMENT_DURATION_US);
    }

    /// The arithmetic above only helps if a REAL preview leg actually negotiates a
    /// framerate onto the appsink caps the step is latched from — otherwise every
    /// source silently takes the 30 fps fallback and nothing changes on the board.
    #[test]
    fn preview_sink_caps_carry_the_negotiated_framerate() {
        use cerastream_core::graph::{
            self, AudioCodec, EncodeSpec, Framerate, PlatformProfile, RealizedGraph, Resolution,
            SourceKind,
        };
        use cerastream_core::preview::{splice_preview, PreviewLegSpec};

        if gst::init().is_err() {
            skip!("preview_sink_caps_framerate: gstreamer init failed");
            return;
        }
        // The graph always includes textoverlay; it is valve-toggled, never absent.
        // Debian and Ubuntu ship it in gstreamer1.0-x, not in plugins-base.
        for f in [
            "videotestsrc",
            "x264enc",
            "h264parse",
            "appsink",
            "tee",
            "valve",
            "textoverlay",
        ] {
            if gst::ElementFactory::find(f).is_none() {
                skip!("preview_sink_caps_framerate: '{f}' unavailable");
                return;
            }
        }

        let base = graph::build(
            PlatformProfile::Generic,
            SourceKind::TestPattern,
            EncodeSpec::new(VideoCodec::X264, AudioCodec::Opus),
            &Overrides {
                resolution: Some(Resolution::P720),
                framerate: Some(Framerate::F60),
                ..Default::default()
            },
        )
        .expect("base program graph");
        let mut spec = video_only(&base);
        splice_preview(&mut spec, &PreviewLegSpec::default()).expect("splice preview leg");
        let realized = RealizedGraph::realize(&spec).expect("realize spliced pipeline");
        let pipeline = realized.pipeline().clone();

        let mut leg = PreviewLeg::from_pipeline(&pipeline).expect("preview leg present");
        pipeline.set_state(gst::State::Playing).expect("PLAYING");
        leg.activate().expect("writable preview valve");

        let sink = leg.sink().clone();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut caps = None;
        while std::time::Instant::now() < deadline && caps.is_none() {
            caps = sink.static_pad("sink").and_then(|p| p.current_caps());
            if caps.is_none() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = pipeline.set_state(gst::State::Null);

        let caps = caps.expect("the preview appsink negotiated caps");
        let rate = framerate_from_caps(&caps);
        assert_eq!(
            rate,
            Some(gst::Fraction::new(60, 1)),
            "a 60 fps preview leg must publish framerate on its appsink caps, got {rate:?} \
             from {caps}"
        );
        assert_eq!(mse_frame_step_us(rate), 16_667);
    }

    /// A minimal realizable stand-in for the idle-preview pipeline: it reaches
    /// PLAYING like the real one and owns a real bus, which is all the post-probe
    /// error path needs. No capture device is involved, so the test is hermetic.
    #[cfg(test)]
    fn fake_playing_pipeline() -> Option<IdlePreviewPipeline> {
        use cerastream_core::graph::spec::{ElementSpec, GraphSpec, Role};

        if gst::init().is_err() {
            return None;
        }
        for f in ["videotestsrc", "appsink"] {
            gst::ElementFactory::find(f)?;
        }
        let mut g = GraphSpec::new();
        let src = g.push(ElementSpec::new("videotestsrc").prop("is-live", "true"));
        let sink = g.push(
            ElementSpec::new("appsink")
                .named("appsink", Role::ProgramSink)
                .prop("sync", "false")
                .prop("max-buffers", "1")
                .prop("drop", "true"),
        );
        g.link(src, sink);
        IdlePreviewPipeline::realize(&g).ok()
    }

    /// The `play_bounded` masking defect: an error the pipeline posts AFTER the
    /// bounded probe already declared it PLAYING must still reach the preview
    /// client as a typed `preview-error`, never vanish into an unread bus.
    #[test]
    fn post_probe_pipeline_error_surfaces_as_a_typed_preview_error() {
        let Some(pipeline) = fake_playing_pipeline() else {
            skip!("post_probe_pipeline_error: gstreamer unavailable");
            return;
        };
        let (publisher, mut rx) = broadcast::channel(8);

        let outcome = play_and_watch(pipeline, &publisher, None);
        let IdleBuildOutcome::Built(pipeline, _) = outcome else {
            panic!("the fake pipeline must reach PLAYING so the probe passes first");
        };

        let bus = pipeline.pipeline().bus().expect("pipeline bus");
        bus.post(
            gst::message::Error::builder(gst::ResourceError::Read, "capture died after PLAYING")
                .build(),
        )
        .expect("post the post-probe error");

        let event = rx.try_recv();
        pipeline.stop();
        match event {
            Ok(PreviewEvent::SourceFailed(reason)) => {
                assert_eq!(reason, PreviewSourceFailure::PipelineFailed);
            }
            other => panic!(
                "a post-probe pipeline error was swallowed: expected a typed \
                 PreviewEvent::SourceFailed, got {other:?}"
            ),
        }
    }

    /// A post-probe V4L2 `EBUSY` keeps its own reason: the device was taken by
    /// someone else, which CeraUI renders differently from a broken pipeline.
    #[test]
    fn post_probe_busy_error_surfaces_as_device_busy() {
        let Some(pipeline) = fake_playing_pipeline() else {
            skip!("post_probe_busy_error: gstreamer unavailable");
            return;
        };
        let (publisher, mut rx) = broadcast::channel(8);

        let IdleBuildOutcome::Built(pipeline, _) = play_and_watch(pipeline, &publisher, None)
        else {
            panic!("the fake pipeline must reach PLAYING so the probe passes first");
        };

        let bus = pipeline.pipeline().bus().expect("pipeline bus");
        bus.post(
            gst::message::Error::builder(gst::ResourceError::Busy, "device claimed elsewhere")
                .build(),
        )
        .expect("post the post-probe error");

        let event = rx.try_recv();
        pipeline.stop();
        assert!(
            matches!(
                event,
                Ok(PreviewEvent::SourceFailed(PreviewSourceFailure::DeviceBusy))
            ),
            "a post-probe EBUSY must surface as device-busy, got {event:?}"
        );
    }

    /// Drop the audio source branch (everything reachable forward from the
    /// audio source, short of the mux) so the spliced program graph realizes as a
    /// hermetic video-only pipeline — the preview leg taps raw video only, so no
    /// audio encoder is needed. Mirrors `tests/preview_live.rs::video_only`.
    #[cfg(test)]
    fn video_only(spec: &cerastream_core::graph::GraphSpec) -> cerastream_core::graph::GraphSpec {
        use cerastream_core::graph::spec::Link;
        use cerastream_core::graph::Role;

        let (Some(mux), Some(start)) = (
            spec.role_index(Role::Mux),
            spec.role_index(Role::AudioSource),
        ) else {
            return spec.clone();
        };
        let mut drop = std::collections::BTreeSet::new();
        let mut stack = vec![start];
        while let Some(n) = stack.pop() {
            if n == mux || !drop.insert(n) {
                continue;
            }
            for l in &spec.links {
                if l.from == n && l.to != mux {
                    stack.push(l.to);
                }
            }
        }
        let mut remap = vec![usize::MAX; spec.elements.len()];
        let mut out = cerastream_core::graph::GraphSpec::new();
        for (i, e) in spec.elements.iter().enumerate() {
            if !drop.contains(&i) {
                remap[i] = out.push(e.clone());
            }
        }
        for l in &spec.links {
            if !drop.contains(&l.from) && !drop.contains(&l.to) {
                out.links.push(Link {
                    from: remap[l.from],
                    from_pad: l.from_pad.clone(),
                    to: remap[l.to],
                    to_pad: l.to_pad.clone(),
                });
            }
        }
        out
    }

    /// Live proof of the active-stream gap fix: the program-tap preview leg built
    /// during an ACTIVE session must serve MSE fMP4 (init segment + media
    /// segments), not only the WebCodecs AU stream. Before the fix, `build.rs`
    /// attached the publisher with `mse_src = None`, so an MSE client mid-stream
    /// got no video — this asserts the muxer is now wired.
    #[test]
    fn active_session_preview_leg_serves_mse_fmp4_mid_stream() {
        use std::time::{Duration, Instant};

        use cerastream_core::graph::{
            self, AudioCodec, EncodeSpec, Framerate, PlatformProfile, RealizedGraph, Resolution,
            SourceKind,
        };
        use cerastream_core::preview::{splice_preview, PreviewLegSpec};

        if gst::init().is_err() {
            skip!("active_session_preview_mse: gstreamer init failed");
            return;
        }
        for f in [
            "videotestsrc",
            "capsfilter",
            "queue",
            "textoverlay",
            "videoconvert",
            "videoscale",
            "x264enc",
            "h264parse",
            "mpegtsmux",
            "appsink",
            "tee",
            "valve",
            "mp4mux",
        ] {
            if gst::ElementFactory::find(f).is_none() {
                skip!("active_session_preview_mse: '{f}' unavailable");
                return;
            }
        }

        // The full program graph (real videotestsrc source → program x264 encoder),
        // audio pruned, with the preview leg spliced onto the raw video feeding the
        // program encoder — the same tap `build_transcode_session` installs.
        let base = graph::build(
            PlatformProfile::Generic,
            SourceKind::TestPattern,
            EncodeSpec::new(VideoCodec::X264, AudioCodec::Opus),
            &Overrides {
                resolution: Some(Resolution::P720),
                framerate: Some(Framerate::F30),
                ..Default::default()
            },
        )
        .expect("base program graph");
        let mut spec = video_only(&base);
        splice_preview(&mut spec, &PreviewLegSpec::default()).expect("splice preview leg");
        let realized = RealizedGraph::realize(&spec).expect("realize spliced pipeline");
        let pipeline = realized.pipeline().clone();

        // Drain the program appsink so the program mux never backpressures the
        // shared videotestsrc that also feeds the preview tee.
        if let Some(program) = realized.program_sink() {
            if let Ok(sink) = program.element().clone().dynamic_cast::<gst_app::AppSink>() {
                sink.set_property("emit-signals", false);
                sink.set_callbacks(
                    gst_app::AppSinkCallbacks::builder()
                        .new_sample(|s| {
                            let _ = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                            Ok(gst::FlowSuccess::Ok)
                        })
                        .build(),
                );
            }
        }

        // The code under test: attach the active-session publisher, which stands up
        // the sidecar MSE muxer and wires it to the program-tap leg.
        let mut leg = PreviewLeg::from_pipeline(&pipeline).expect("preview leg present");
        let (publisher, mut rx) = broadcast::channel(256);
        let init_slot: Arc<Mutex<Option<CodecConfig>>> = Arc::new(Mutex::new(None));
        attach_session_preview_publisher(&mut leg, publisher, Arc::clone(&init_slot))
            .expect("publisher");
        leg.enable_mse();

        let mut iter = pipeline.iterate_elements();
        while let Ok(Some(e)) = iter.next() {
            if e.factory().is_some_and(|f| f.name() == "videotestsrc") {
                e.set_property("is-live", true);
            }
        }
        // Reach PLAYING first, then activate the leg — the production order (a WS
        // consumer activates the tap after the session is already streaming).
        pipeline.set_state(gst::State::Playing).expect("PLAYING");
        leg.activate().expect("writable preview valve");

        // Pull the preview bus until BOTH an MSE init segment and a media segment
        // arrive (or the deadline elapses) — proving fMP4 flows mid-stream.
        let mut mse_config = false;
        let mut mse_segment = false;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && !(mse_config && mse_segment) {
            match rx.try_recv() {
                Ok(PreviewEvent::Config(CodecConfig::Mse { .. })) => mse_config = true,
                Ok(PreviewEvent::MseSegment(_)) => mse_segment = true,
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(broadcast::error::TryRecvError::Closed) => break,
            }
        }

        let _ = pipeline.set_state(gst::State::Null);

        assert!(
            mse_config,
            "active-session preview must emit an MSE init segment (Config::Mse) mid-stream"
        );
        assert!(
            mse_segment,
            "active-session preview must emit MSE media segments mid-stream"
        );
        // `mp4mux` emits `ftyp`+`moov` once per session, so this captured copy is
        // the ONLY init a dial arriving later in the same stream can be given.
        assert!(
            matches!(*init_slot.lock(), Some(CodecConfig::Mse { .. })),
            "the session publisher must capture its init segment for the dials that \
             arrive after `mp4mux` has already emitted it"
        );
    }
}
