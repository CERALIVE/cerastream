//! An out-of-process preflight for hardware video encoders.
//!
//! WHY OUT OF PROCESS. A hardware encoder is a thin GStreamer wrapper over a
//! vendor C library talking to a kernel driver, and the two can disagree about
//! the configuration they exchange. Measured on a Rock 5B+ asked for 4K59.94
//! H.265 — the RK3588 platform DEFAULT codec — the driver rejects the encoder
//! configuration and librockchip-mpp then walks an out-of-range buffer index
//! instead of surfacing the rejection:
//!
//! ```text
//! h265e_api:      h265e_proc_prep_cfg MPP_ENC_SET_PREP_CFG w:h [3840:2160]
//! mpp_serivce:    mpp_service_cmd_send ioctl MPP_IOC_CFG_V1 failed ret -1 errno 22
//! hal_h265e_v580: hal_h265e_v580_start send cmd failed 22            (x4)
//! hal_bufs:       hal_bufs_get_buf invalid input impl 0x… buf_idx 4
//! systemd[1]:     cerastream.service: Main process exited, code=killed, status=11/SEGV
//! ```
//!
//! A SIGSEGV cannot be caught, so no amount of in-process error handling turns
//! that into a typed error: the whole engine dies and systemd restarts it, which
//! is exactly what an operator saw when they asked for 4K H.265. The only way to
//! learn the answer without dying is to let a CHILD die instead. The child is
//! this same binary re-invoked as `cerastream probe-encoder`, which builds the
//! minimal graph that reaches encoder init and exits.
//!
//! Whether the rejection is specific to this geometry is NOT assumed: the probe
//! is keyed on the full `(platform, codec, resolution, framerate)` tuple, so a
//! board that encodes 1080p H.265 happily and refuses 4K59.94 is answered
//! correctly without anyone having to know that in advance.
//!
//! FAIL-OPEN ON UNKNOWN. A probe that could not be spawned, or that outran its
//! deadline, says nothing about the encoder — only about the probe. Blocking on
//! that would strand a working board, so an inconclusive probe permits the
//! encode. Only a child that actually died or actually refused blocks it.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use cerastream_core::graph::{config_mapping, Framerate, Resolution, VideoCodec};
use cerastream_hal::platform::Slot;
use cerastream_hal::{Codec, HardwareKind};
use cerastream_ipc::error::EngineError;
use parking_lot::Mutex;

use super::mic_routes::CaptureRelease;
use super::platform_plan::PlatformPlan;

/// How long a child gets to reach encoder init and exit.
///
/// Sized well under CeraUI's 10 s `start` RPC deadline: a probe that has not
/// answered by then is treated as inconclusive rather than allowed to eat the
/// caller's whole budget.
const PROBE_DEADLINE: Duration = Duration::from_secs(5);

/// How often the parent looks in on the child while waiting.
const PROBE_POLL: Duration = Duration::from_millis(25);

/// The encode the probe is asked about — the exact tuple encoder init is
/// parameterised by, and the cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct EncoderProbeRequest {
    pub platform: HardwareKind,
    pub codec: VideoCodec,
    pub resolution: Resolution,
    pub framerate: Framerate,
}

/// What the child's fate says about the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncoderProbeVerdict {
    /// The child reached encoder init and exited cleanly.
    Usable,
    /// The child died on a signal — the encoder took the process down with it.
    Crashed,
    /// The child exited non-zero — the encoder refused the configuration.
    Refused,
    /// The probe itself did not conclude. Says nothing about the encoder.
    Inconclusive,
}

impl EncoderProbeVerdict {
    /// Whether a session may be built with this encoder.
    ///
    /// [`Inconclusive`](Self::Inconclusive) permits: see the fail-open note on
    /// this module.
    const fn permits_encode(self) -> bool {
        matches!(self, Self::Usable | Self::Inconclusive)
    }
}

/// The process-wide verdict cache.
///
/// Process-wide rather than per-session because the answer is a property of the
/// image and the silicon, not of a stream: an encoder that segfaults once will
/// segfault again, and re-probing per `start` would spend the caller's RPC
/// budget re-learning it.
fn cache() -> &'static Mutex<HashMap<EncoderProbeRequest, EncoderProbeVerdict>> {
    static CACHE: OnceLock<Mutex<HashMap<EncoderProbeRequest, EncoderProbeVerdict>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Reject an encode the board's encoder cannot survive, BEFORE it is built into
/// a live session.
///
/// Software encoders are never probed: `x264enc` has no vendor library or kernel
/// driver to disagree with, so the cost would buy nothing.
///
/// # Errors
/// [`EngineError::ParamsInvalid`] naming the encoder and the observed failure,
/// so a caller can degrade to the other codec instead of watching the service
/// restart.
pub(crate) fn ensure_encoder_survives(
    plan: PlatformPlan,
    req: EncoderProbeRequest,
    owner: Option<&CaptureRelease>,
) -> Result<(), EngineError> {
    let codec = match req.codec {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::H265 => Codec::H265,
        VideoCodec::X264 => return Ok(()),
    };
    if !plan.from_specific(Slot::Encode(codec)) {
        return Ok(());
    }
    let mut failure = None;
    let verdict = cached_verdict(req, |req| {
        match run_probe_child(owner, move || spawn_probe(req)) {
            Ok(verdict) => verdict,
            Err(error) => {
                failure = Some(error);
                EncoderProbeVerdict::Inconclusive
            }
        }
    });
    if let Some(error) = failure {
        return Err(error);
    }
    if verdict.permits_encode() {
        return Ok(());
    }
    let (w, h) = req.resolution.dims();
    Err(EngineError::ParamsInvalid(format!(
        "the board's {codec:?} encoder cannot encode {w}x{h}@{fps} on this image \
         (preflight verdict: {verdict:?}); select another codec",
        codec = req.codec,
        fps = req.framerate.fraction(),
    )))
}

fn cached_verdict(
    req: EncoderProbeRequest,
    probe: impl FnOnce(EncoderProbeRequest) -> EncoderProbeVerdict,
) -> EncoderProbeVerdict {
    if let Some(known) = cache().lock().get(&req) {
        return *known;
    }
    let verdict = probe(req);
    // An inconclusive probe is not knowledge, so it is not remembered: a probe
    // that lost a spawn race must not permanently mask a real answer.
    if verdict != EncoderProbeVerdict::Inconclusive {
        cache().lock().insert(req, verdict);
    }
    verdict
}

fn spawn_probe(req: EncoderProbeRequest) -> std::io::Result<std::process::Child> {
    Command::new(std::env::current_exe()?)
        .arg("probe-encoder")
        .args(["--platform", req.platform.as_str()])
        .args(["--codec", codec_token(req.codec)])
        .args([
            "--resolution",
            &config_mapping::resolution_to_wire(req.resolution),
        ])
        .args([
            "--framerate",
            &config_mapping::framerate_to_wire(req.framerate).to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

pub(super) fn run_probe_child(
    owner: Option<&CaptureRelease>,
    spawn: impl FnOnce() -> std::io::Result<std::process::Child> + Send + 'static,
) -> Result<EncoderProbeVerdict, EngineError> {
    let build_end = owner.and_then(CaptureRelease::build_deadline);
    let local_end = Instant::now() + PROBE_DEADLINE;
    let end = build_end.map_or(local_end, |end| end.min(local_end));
    let cancel = owner.and_then(CaptureRelease::cancel);
    let probe = move || {
        if cancel
            .as_ref()
            .is_some_and(|cancel| cancel.check().is_err())
        {
            return Err(EngineError::StartCancelled);
        }
        if Instant::now() >= end {
            return Ok(EncoderProbeVerdict::Inconclusive);
        }
        Ok(match spawn() {
            Ok(child) => await_verdict(child, end),
            Err(_) => EncoderProbeVerdict::Inconclusive,
        })
    };
    if let Some((owner, build_end)) = owner.zip(build_end) {
        // Reaping can outlive the caller. The same slot as capture owns the
        // worker until the child has actually exited.
        if Instant::now() >= build_end {
            return Err(super::change_policy::build_timeout());
        }
        let verdict = owner.run_encoder_probe(build_end, probe);
        if Instant::now() >= build_end {
            return Err(super::change_policy::build_timeout());
        }
        return verdict
            .ok_or_else(|| EngineError::Internal("guarded encoder probe did not settle".into()))?;
    }
    probe()
}

fn await_verdict(mut child: std::process::Child, deadline: Instant) -> EncoderProbeVerdict {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => return classify_exit(&status),
            Ok(None) => {}
            Err(_) => break,
        }
        std::thread::sleep(PROBE_POLL.min(remaining));
    }
    let _ = child.kill();
    let _ = child.wait();
    EncoderProbeVerdict::Inconclusive
}

/// A child that died on a signal took the encoder's fault with it; one that
/// merely exited non-zero refused the configuration in an orderly way. The two
/// are reported separately because only the first is the crash this exists for.
fn classify_exit(status: &std::process::ExitStatus) -> EncoderProbeVerdict {
    if status.success() {
        return EncoderProbeVerdict::Usable;
    }
    match status.code() {
        Some(_) => EncoderProbeVerdict::Refused,
        None => EncoderProbeVerdict::Crashed,
    }
}

pub(crate) fn codec_token(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::X264 => "x264",
        VideoCodec::H264 => VideoCodec::H264.info().wire_token,
        VideoCodec::H265 => VideoCodec::H265.info().wire_token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_gop_and_encoder_preflights_cannot_spend_fresh_build_windows() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer_app as gst_app;

        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let video = gst::ElementFactory::make("videotestsrc")
            .property("num-buffers", 1i32)
            .build()
            .unwrap();
        let delay = gst::ElementFactory::make("identity")
            .property("sleep-time", 750_000u32)
            .build()
            .unwrap();
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline
            .add_many([&video, &delay, sink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&video, &delay, sink.upcast_ref()]).unwrap();
        let start = Instant::now();
        let end = start + Duration::from_millis(1_400);
        let owner = CaptureRelease::building(end, None);

        let gop = super::super::probe::observe_gop(&pipeline, sink, start, Some(&owner)).unwrap();
        // One frame followed by EOS has no measurable keyframe cadence, so Auto
        // would try transcode. No video device or hardware encoder is opened.
        assert!(matches!(gop, super::super::GopProbe::Unknown { .. }));
        assert_eq!(pipeline.current_state(), gst::State::Null);
        let (spawned, spawned_child) = std::sync::mpsc::channel();
        let verdict = run_probe_child(Some(&owner), move || {
            let child = Command::new("/usr/bin/sleep").arg("1.1").spawn()?;
            spawned.send(child.id()).unwrap();
            Ok(child)
        });
        let elapsed = start.elapsed();
        let child_id = spawned_child.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            owner.release_all(),
            "the retained encoder probe must be joined"
        );
        assert!(
            !std::path::Path::new(&format!("/proc/{child_id}")).exists(),
            "the probe child must be reaped"
        );
        assert_eq!(
            verdict.unwrap_err().to_string(),
            "internal engine error: guarded build deadline exhausted",
        );
        assert!(
            elapsed < Duration::from_millis(1_700),
            "fresh child timeout would overrun: {elapsed:?}"
        );
    }

    fn request(platform: HardwareKind, codec: VideoCodec) -> EncoderProbeRequest {
        EncoderProbeRequest {
            platform,
            codec,
            resolution: Resolution::P2160,
            framerate: Framerate::F5994,
        }
    }

    #[test]
    fn a_software_platform_is_never_probed() {
        // Given a generic (software-encoder) platform,
        // When the preflight runs,
        // Then it permits without spawning anything — x264enc has no vendor
        // library or kernel driver to disagree with.
        assert!(ensure_encoder_survives(
            PlatformPlan::new(HardwareKind::Generic),
            request(HardwareKind::Generic, VideoCodec::H264),
            None,
        )
        .is_ok());
        assert!(ensure_encoder_survives(
            PlatformPlan::new(HardwareKind::Rk3588),
            request(HardwareKind::Rk3588, VideoCodec::X264),
            None,
        )
        .is_ok());
    }

    #[test]
    fn a_general_layer_encoder_is_not_probed_on_a_hardware_platform() {
        static CHAIN: cerastream_hal::platform::Chain = cerastream_hal::platform::Chain {
            board: None,
            specific: &[],
            general: &[&cerastream_hal::platform::layers::generic::LAYER],
            sealed: false,
        };
        let req = request(HardwareKind::N100, VideoCodec::H264);
        cache().lock().insert(req, EncoderProbeVerdict::Crashed);
        let plan = PlatformPlan::from_chain(req.platform, &CHAIN);

        assert!(
            ensure_encoder_survives(plan, req, None).is_ok(),
            "a general-layer encoder must bypass the hardware probe verdict"
        );
    }

    #[test]
    fn a_crashed_probe_becomes_a_typed_error_instead_of_a_dead_service() {
        // Given a hardware encoder whose probe child died on a signal,
        // When the preflight consults it,
        // Then the caller gets a typed, recoverable error naming the codec.
        let req = request(HardwareKind::Rk3588, VideoCodec::H265);
        let verdict = cached_verdict(req, |_| EncoderProbeVerdict::Crashed);
        assert_eq!(verdict, EncoderProbeVerdict::Crashed);
        match ensure_encoder_survives(PlatformPlan::new(req.platform), req, None) {
            Err(EngineError::ParamsInvalid(message)) => {
                assert!(message.contains("H265"), "{message}");
                assert!(message.contains("3840x2160"), "{message}");
            }
            other => panic!("expected a typed ParamsInvalid, got {other:?}"),
        }
    }

    #[test]
    fn an_inconclusive_probe_permits_and_is_not_remembered() {
        // Given a probe that could not conclude,
        // When the verdict is taken twice,
        // Then it permits the encode and is re-run rather than cached — a probe
        // that lost a spawn race must not permanently mask a real answer.
        let req = request(HardwareKind::N100, VideoCodec::H265);
        assert!(EncoderProbeVerdict::Inconclusive.permits_encode());
        let first = cached_verdict(req, |_| EncoderProbeVerdict::Inconclusive);
        assert_eq!(first, EncoderProbeVerdict::Inconclusive);
        let second = cached_verdict(req, |_| EncoderProbeVerdict::Usable);
        assert_eq!(second, EncoderProbeVerdict::Usable);
    }

    #[test]
    fn every_conclusive_probe_failure_refuses_the_encode() {
        assert!(!EncoderProbeVerdict::Crashed.permits_encode());
        assert!(!EncoderProbeVerdict::Refused.permits_encode());
    }

    #[test]
    fn a_usable_verdict_is_answered_from_cache_on_the_second_ask() {
        // Given a hardware encoder that probed clean,
        // When it is asked about again,
        // Then the cached verdict answers and no second child is spawned.
        let req = EncoderProbeRequest {
            resolution: Resolution::P1080,
            ..request(HardwareKind::Jetson, VideoCodec::H265)
        };
        assert_eq!(
            cached_verdict(req, |_| EncoderProbeVerdict::Usable),
            EncoderProbeVerdict::Usable
        );
        assert_eq!(
            cached_verdict(req, |_| panic!("a cached verdict must not re-probe")),
            EncoderProbeVerdict::Usable
        );
    }
}
