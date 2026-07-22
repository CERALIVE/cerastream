//! Preview appsink publishers and the standalone idle-preview pipeline builder,
//! extracted from the preview concern (E5, no behavior change).
//!
//! Pumps encoded access units (and fMP4 segments) from a preview appsink onto the
//! shared preview bus, and builds/plays the on-demand idle-preview pipeline off a
//! selected capture device. The director in [`super::preview_leg`] injects this
//! builder and consumes its [`IdleBuildOutcome`].

use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tokio::sync::broadcast;

use cerastream_core::graph::{Overrides, VideoCodec};
use cerastream_core::preview::{
    build_idle_preview_spec, mse_mime_from_init, mse_muxer_spec, AccessUnit, CodecConfig,
    Fmp4Segmenter, Fmp4Unit, IdleMseMuxer, IdlePreviewPipeline, IdlePreviewSpec, PlayOutcome,
    PreviewEvent, PreviewSourceFailure,
};
use cerastream_core::sources::{DeviceRegistry, DiscoveredDevice, SourceSpec};
use cerastream_hal::HardwareKind;

use super::capture::{resolve_input_kind, CaptureIntent};
use super::devices::capture_video_devices;
use super::preview_leg::IdleBuildOutcome;
use super::probe::resolve_leg_decoder;

/// The bounded window `build_idle_preview_pipeline` watches for an async capture
/// open error (V4L2 `EBUSY`) before declaring the pipeline PLAYING.
const IDLE_PLAY_PROBE: Duration = Duration::from_millis(1500);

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
) {
    // A monotonic 30 fps timeline for the MSE muxer: the idle decode PTS can be
    // absent or non-monotonic (mppjpegdec "cannot generate pts"), and mp4mux's
    // aggregator stalls on out-of-order timestamps. Clean synthetic PTS keep the
    // fMP4 sample durations sane; a preview does not need frame-accurate timing.
    let mse_frame = std::sync::atomic::AtomicU64::new(0);
    const MSE_FRAME_STEP_US: u64 = 33_333;
    sink.set_property("emit-signals", false);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer() {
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
                        if let Some(src) = &mse_src {
                            let n = mse_frame.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let ts = gst::ClockTime::from_useconds(n * MSE_FRAME_STEP_US);
                            let mut mbuf = gst::Buffer::from_mut_slice(map.as_slice().to_vec());
                            if let Some(b) = mbuf.get_mut() {
                                b.set_pts(ts);
                                b.set_dts(ts);
                                b.set_duration(gst::ClockTime::from_useconds(MSE_FRAME_STEP_US));
                            }
                            let _ = src.push_buffer(mbuf);
                        }
                        publish_preview_au(&publisher, keyframe, pts_us, map.as_slice());
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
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
) {
    let segmenter = std::sync::Mutex::new(Fmp4Segmenter::default());
    sink.set_property("emit-signals", false);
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
                let Ok(mut seg) = segmenter.lock() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                for unit in seg.push(map.as_slice()) {
                    match unit {
                        Fmp4Unit::Init(init_segment) => {
                            let Some(mime) = mse_mime_from_init(&init_segment) else {
                                continue;
                            };
                            let _ = publisher.send(PreviewEvent::Config(CodecConfig::Mse {
                                mime,
                                init_segment,
                            }));
                        }
                        Fmp4Unit::Segment(bytes) => {
                            let _ = publisher.send(PreviewEvent::MseSegment(bytes));
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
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
pub(crate) fn build_idle_preview_pipeline(
    registry: &std::sync::Mutex<DeviceRegistry>,
    platform: HardwareKind,
    publisher: &broadcast::Sender<PreviewEvent>,
    input_id: &str,
) -> IdleBuildOutcome {
    let devices = match registry.lock() {
        Ok(guard) => capture_video_devices(&guard),
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let device = match select_idle_device(&devices, input_id) {
        Ok(device) => device,
        Err(failure) => return IdleBuildOutcome::Failed(failure),
    };
    // Idle preview always re-encodes to H.264 for the WS tap, so the output codec
    // here does not affect the picked capture kind; H.264 keeps the prior behavior.
    let kind = match resolve_input_kind(
        CaptureIntent::Auto,
        device,
        &Overrides::default(),
        VideoCodec::H264,
    ) {
        Ok(kind) => kind,
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::SourceUnavailable),
    };
    let decoder = match resolve_leg_decoder(&kind, platform) {
        Ok(decoder) => decoder,
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let source = SourceSpec::build(kind);
    let spec = build_idle_preview_spec(&source, decoder.as_deref(), &IdlePreviewSpec::default());
    let mut pipeline = match IdlePreviewPipeline::realize(&spec) {
        Ok(pipeline) => pipeline,
        Err(_) => return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    };
    let Some(sink) = pipeline.sink() else {
        return IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed);
    };
    // Stand up the standalone MSE muxer so an MSE-tier client is served fMP4. It
    // is best-effort: a muxer build failure leaves WebCodecs preview fully working
    // (MSE clients just see no video), never failing the whole idle preview.
    let mse_src = match IdleMseMuxer::start(&mse_muxer_spec()) {
        Ok(muxer) => {
            if let Some(mse_sink) = muxer.sink() {
                attach_mse_preview_publisher(&mse_sink, publisher.clone());
            }
            let src = muxer.src();
            pipeline.set_mse_muxer(muxer);
            Some(src)
        }
        Err(_) => None,
    };
    attach_preview_publisher(&sink, publisher.clone(), mse_src);
    match pipeline.play_bounded(IDLE_PLAY_PROBE) {
        PlayOutcome::Playing => IdleBuildOutcome::Built(pipeline),
        PlayOutcome::Busy => IdleBuildOutcome::Failed(PreviewSourceFailure::DeviceBusy),
        PlayOutcome::Failed => IdleBuildOutcome::Failed(PreviewSourceFailure::PipelineFailed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
