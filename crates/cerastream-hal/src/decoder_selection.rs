//! Capability-detected decoder selection.
//!
//! Runtime decoder selection is a HAL responsibility distinct from encoder
//! selection ([`crate::PlatformProfile::h265_encoder`] and friends). Encoder
//! selection is a static per-platform match — cerastream knows which encoder
//! belongs on each board. Decoder selection is DYNAMIC because the set of
//! decoder factories the GStreamer registry advertises varies with kernel,
//! driver, and installed plugin package — and hardware plugins (`mppvideodec`,
//! `v4l2slh264dec`, `v4l2slh265dec`) may COEXIST on the same board.
//!
//! # Contract
//!
//! - Detection input is a slice of [`DetectedDecoder`]. The caller enumerates
//!   `gst::ElementFactory::factories_with_type(DECODER, MARGINAL)` and filters
//!   with `ElementFactory::can_sink_any_caps` against [`DecoderCodec::sink_caps`],
//!   classifies each factory as [`DecoderClass::Hardware`] (klass metadata
//!   contains the substring `"Hardware"`) or [`DecoderClass::Software`], and
//!   records the factory's rank. This crate never calls the GStreamer registry
//!   itself, so unit tests never touch it.
//! - Ordering is: (1) per-platform preference hint in declared order — a hint
//!   entry that IS present in the detected set wins immediately; a hint entry
//!   NOT present is silently skipped so the hint can never phantom-select an
//!   undetected factory; (2) fall through to (Hardware > Software), then higher
//!   rank, then lexicographic factory-name for a fully deterministic tiebreak.
//! - The `mpp` + `v4l2sl` coexistence is handled deterministically: both are in
//!   the RK3588 hint and `mppvideodec` is declared first, so the tie resolves to
//!   `mppvideodec` — preserving golden parity with the legacy hardcode in
//!   `cerastream-core/src/graph/builder.rs`.
//! - Kernel version is NEVER read by this module. The GStreamer registry is the
//!   source of truth for what CAN decode on this host; the kernel just
//!   determines the population of that registry, which is an upstream concern.
//! - Selection is pure and idempotent; the consumer is expected to run
//!   detection once per process and cache the result.

use crate::types::HardwareKind;

/// Codec family a decoder consumes.
///
/// The caller enumerates decoder factories with `can_sink_any_caps` filtered by
/// [`DecoderCodec::sink_caps`] and passes each codec's detected set to
/// [`select_decoder`] independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecoderCodec {
    /// H.264 / AVC.
    H264,
    /// H.265 / HEVC.
    H265,
    /// Motion JPEG (`image/jpeg`).
    Mjpeg,
}

impl DecoderCodec {
    /// GStreamer caps string the decoder must sink.
    ///
    /// This is the caps template the caller passes to
    /// `ElementFactory::can_sink_any_caps(gst::Caps::from_str(...))` when
    /// filtering the registry. Kept `const` so callers can `match` on it.
    #[must_use]
    pub const fn sink_caps(self) -> &'static str {
        match self {
            Self::H264 => "video/x-h264",
            Self::H265 => "video/x-h265",
            Self::Mjpeg => "image/jpeg",
        }
    }
}

/// Classification of a detected decoder factory as reported by its GStreamer
/// klass metadata.
///
/// A factory whose klass string contains the substring `"Hardware"` is
/// [`DecoderClass::Hardware`] (e.g. `mppvideodec` klass
/// `Codec/Decoder/Video/Hardware`); every other classification (`Codec/Decoder/Video`,
/// `Codec/Parser/Video`, etc.) is [`DecoderClass::Software`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderClass {
    /// Hardware-accelerated decoder (klass contains "Hardware").
    Hardware,
    /// Software / CPU decoder.
    Software,
}

/// One decoder factory the caller detected in the GStreamer registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedDecoder {
    /// The factory's name — the exact string the GStreamer registry advertises
    /// (e.g. `"mppvideodec"`, `"avdec_h264"`).
    pub factory: String,
    /// Hardware vs software (from klass metadata).
    pub class: DecoderClass,
    /// The factory's rank — used only as a tiebreaker when the platform hint
    /// list matches no candidate. GStreamer ranks are typically `NONE=0`,
    /// `MARGINAL=64`, `SECONDARY=128`, `PRIMARY=256`.
    pub rank: i32,
}

impl DetectedDecoder {
    /// Convenience constructor for test fixtures and real detection wiring.
    #[must_use]
    pub fn new(factory: impl Into<String>, class: DecoderClass, rank: i32) -> Self {
        Self {
            factory: factory.into(),
            class,
            rank,
        }
    }
}

/// The result of a decoder selection: the GStreamer factory name to
/// instantiate, plus provenance flags.
///
/// The `element` string is what the consumer feeds to
/// `gst::ElementFactory::make(...)` or `cerastream_core::graph::spec::ElementSpec::new(...)`.
/// No static properties are attached — property assignment (e.g.
/// `mppvideodec format=11`, split-mode dimensions) belongs at the pipeline call
/// site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderSpec {
    /// GStreamer factory name of the chosen decoder.
    pub element: String,
    /// The codec this decoder consumes.
    pub codec: DecoderCodec,
    /// Class of the chosen decoder — mirrors the picked [`DetectedDecoder`].
    pub class: DecoderClass,
    /// `true` when the chosen decoder is software AND no hardware candidate was
    /// detected on this platform. The caller should emit a "software fallback"
    /// warning or a status frame flag; core plumbing MUST NOT swallow this
    /// silently.
    pub software_fallback: bool,
}

/// Reasons [`select_decoder`] can fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecoderSelectionError {
    /// The detected-candidate list was empty — the GStreamer registry
    /// advertises no decoder for the requested caps on this system. The
    /// consumer decides whether to surface a typed error to the operator or to
    /// insert a `decodebin` last-resort autoplugger; the pure selection
    /// function never picks one implicitly (that would defeat detection).
    NoCandidates {
        /// The codec no decoder factory sinks on this system.
        codec: DecoderCodec,
    },
}

impl core::fmt::Display for DecoderSelectionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoCandidates { codec } => {
                write!(f, "no GStreamer decoder available for codec {codec:?}")
            }
        }
    }
}

impl std::error::Error for DecoderSelectionError {}

/// Per-platform decoder preference-hint list, in priority order.
///
/// The hint is a small, hand-curated list of factory NAMES. It only breaks ties
/// among candidates the caller already detected — a hint entry that is NOT in
/// the detected set is silently skipped, so the hint can never phantom-select
/// an undetected factory.
///
/// The lists intentionally lead with the hardware factory each platform ships
/// with, then the platform's secondary hardware option (where one exists), then
/// the universal software floor for that codec. RK3588 kernel 6.1 ships both
/// `mppvideodec` and `v4l2slh26xdec` simultaneously — declaring `mppvideodec`
/// first is what preserves golden-parity with the legacy hardcode in
/// `cerastream-core/src/graph/builder.rs` (where every RK3588 decode leg
/// instantiated `mppvideodec`).
///
/// `decodebin` is intentionally NOT in the hint list — a "just pick any
/// autoplugger" fallback is a consumer-side decision, not a preference the
/// selection function should make silently on the operator's behalf.
#[must_use]
pub fn preference_hint(codec: DecoderCodec, platform: HardwareKind) -> &'static [&'static str] {
    match (codec, platform) {
        // H.264
        (DecoderCodec::H264, HardwareKind::Rk3588) => &["mppvideodec"],
        (DecoderCodec::H264, HardwareKind::N100) => &["qsvh264dec", "vah264dec", "avdec_h264"],
        (DecoderCodec::H264, HardwareKind::Jetson) => &["nvv4l2decoder", "avdec_h264"],
        (DecoderCodec::H264, HardwareKind::Generic) => &["avdec_h264", "openh264dec"],
        // H.265
        (DecoderCodec::H265, HardwareKind::Rk3588) => &["mppvideodec"],
        (DecoderCodec::H265, HardwareKind::N100) => &["qsvh265dec", "vah265dec", "avdec_h265"],
        (DecoderCodec::H265, HardwareKind::Jetson) => &["nvv4l2decoder", "avdec_h265"],
        (DecoderCodec::H265, HardwareKind::Generic) => &["avdec_h265"],
        // MJPEG
        (DecoderCodec::Mjpeg, HardwareKind::Rk3588) => &["mppjpegdec"],
        (DecoderCodec::Mjpeg, HardwareKind::N100) => &["vajpegdec", "jpegdec"],
        (DecoderCodec::Mjpeg, HardwareKind::Jetson) => &["jpegdec"],
        (DecoderCodec::Mjpeg, HardwareKind::Generic) => &["jpegdec"],
    }
}

/// Pick the best-ranked decoder from a detected set.
///
/// # Errors
///
/// Returns [`DecoderSelectionError::NoCandidates`] when `detected` is empty.
/// The pure function never falls back to `decodebin` implicitly — that
/// decision belongs to the consumer.
pub fn select_decoder(
    codec: DecoderCodec,
    detected: &[DetectedDecoder],
    platform: HardwareKind,
) -> Result<DecoderSpec, DecoderSelectionError> {
    let detected = if platform == HardwareKind::Rk3588 {
        let permitted = preference_hint(codec, platform);
        detected
            .iter()
            .filter(|candidate| permitted.contains(&candidate.factory.as_str()))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        detected.to_vec()
    };
    if detected.is_empty() {
        return Err(DecoderSelectionError::NoCandidates { codec });
    }

    let has_hardware = detected.iter().any(|d| d.class == DecoderClass::Hardware);
    let hint = preference_hint(codec, platform);

    // (1) Preference hint in declared order — the first hint entry that also
    //     appears in the detected set wins. A hint entry not in the detected
    //     set is silently skipped; the hint can never phantom-select an
    //     undetected factory.
    for name in hint {
        if let Some(candidate) = detected.iter().find(|d| d.factory == *name) {
            return Ok(spec_from(candidate, codec, has_hardware));
        }
    }

    // (2) No hint match: pick by class (Hardware > Software), then higher rank,
    //     then lexicographic factory-name for determinism.
    let mut ranked: Vec<&DetectedDecoder> = detected.iter().collect();
    ranked.sort_by(|a, b| {
        // false < true so "not hardware" sorted last => hardware wins.
        (a.class != DecoderClass::Hardware)
            .cmp(&(b.class != DecoderClass::Hardware))
            .then_with(|| b.rank.cmp(&a.rank))
            .then_with(|| a.factory.cmp(&b.factory))
    });

    // Safe: NoCandidates returned above when detected was empty.
    let chosen = ranked[0];
    Ok(spec_from(chosen, codec, has_hardware))
}

fn spec_from(candidate: &DetectedDecoder, codec: DecoderCodec, has_hardware: bool) -> DecoderSpec {
    DecoderSpec {
        element: candidate.factory.clone(),
        codec,
        class: candidate.class,
        software_fallback: candidate.class == DecoderClass::Software && !has_hardware,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Factory ranks GStreamer commonly emits. Only used as tiebreakers here.
    const RANK_PRIMARY: i32 = 256;
    const RANK_SECONDARY: i32 = 128;
    const RANK_MARGINAL: i32 = 64;

    fn hw(factory: &str) -> DetectedDecoder {
        DetectedDecoder::new(factory, DecoderClass::Hardware, RANK_PRIMARY)
    }

    fn sw(factory: &str) -> DetectedDecoder {
        DetectedDecoder::new(factory, DecoderClass::Software, RANK_SECONDARY)
    }

    // --- Golden parity (RK3588) -------------------------------------------

    #[test]
    fn rk3588_h264_mpp_only_picks_mppvideodec_golden_parity() {
        // Mirrors the legacy hardcode in cerastream-core/src/graph/builder.rs
        // (rk_libuvc_h264 / rk_libuvc_h265 / rk_rtmp all use mppvideodec).
        let spec = select_decoder(
            DecoderCodec::H264,
            &[hw("mppvideodec")],
            HardwareKind::Rk3588,
        )
        .expect("mpp detected");
        assert_eq!(spec.element, "mppvideodec");
        assert_eq!(spec.class, DecoderClass::Hardware);
        assert!(!spec.software_fallback);
    }

    #[test]
    fn rk3588_h265_mpp_only_picks_mppvideodec_golden_parity() {
        let spec = select_decoder(
            DecoderCodec::H265,
            &[hw("mppvideodec")],
            HardwareKind::Rk3588,
        )
        .expect("mpp detected");
        assert_eq!(spec.element, "mppvideodec");
        assert_eq!(spec.class, DecoderClass::Hardware);
        assert!(!spec.software_fallback);
    }

    // --- v4l2sl only ------------------------------------------------------

    #[test]
    fn rk3588_h264_v4l2sl_only_is_decoder_unavailable() {
        let error = select_decoder(
            DecoderCodec::H264,
            &[hw("v4l2slh264dec")],
            HardwareKind::Rk3588,
        )
        .expect_err("RK3588 admits only the MPP decoder");
        assert_eq!(
            error,
            DecoderSelectionError::NoCandidates {
                codec: DecoderCodec::H264
            }
        );
    }

    #[test]
    fn rk3588_h265_v4l2sl_only_is_decoder_unavailable() {
        let error = select_decoder(
            DecoderCodec::H265,
            &[hw("v4l2slh265dec")],
            HardwareKind::Rk3588,
        )
        .expect_err("RK3588 admits only the MPP decoder");
        assert_eq!(
            error,
            DecoderSelectionError::NoCandidates {
                codec: DecoderCodec::H265
            }
        );
    }

    // --- Coexistence (mpp + v4l2sl) --------------------------------------

    /// DOCUMENTED CHOICE: when RK3588 kernel 6.1 exposes BOTH `mppvideodec`
    /// and `v4l2slh26xdec` in the registry, the hint declares `mppvideodec`
    /// first and it wins — the tie resolves deterministically and preserves
    /// golden parity with the legacy `cerastream-core/src/graph/builder.rs`
    /// hardcode.
    #[test]
    fn rk3588_h264_mpp_beats_v4l2sl_when_both_detected() {
        let spec = select_decoder(
            DecoderCodec::H264,
            &[hw("mppvideodec"), hw("v4l2slh264dec")],
            HardwareKind::Rk3588,
        )
        .expect("both detected");
        assert_eq!(spec.element, "mppvideodec");
    }

    #[test]
    fn rk3588_h265_mpp_beats_v4l2sl_when_both_detected() {
        // The reversed detection order MUST NOT change the outcome — the hint
        // is authoritative, not the input ordering.
        let spec = select_decoder(
            DecoderCodec::H265,
            &[hw("v4l2slh265dec"), hw("mppvideodec")],
            HardwareKind::Rk3588,
        )
        .expect("both detected");
        assert_eq!(spec.element, "mppvideodec");
    }

    // --- Software-only fallback ------------------------------------------

    #[test]
    fn rk3588_h264_software_only_is_decoder_unavailable() {
        let error = select_decoder(
            DecoderCodec::H264,
            &[sw("avdec_h264")],
            HardwareKind::Rk3588,
        )
        .expect_err("software decode is forbidden on RK3588");
        assert_eq!(
            error,
            DecoderSelectionError::NoCandidates {
                codec: DecoderCodec::H264
            }
        );
    }

    #[test]
    fn generic_h264_avdec_no_warning_flag() {
        // On the Generic platform, software IS the intended path — no warning.
        let spec = select_decoder(
            DecoderCodec::H264,
            &[sw("avdec_h264")],
            HardwareKind::Generic,
        )
        .expect("avdec detected");
        assert_eq!(spec.element, "avdec_h264");
        // Even on Generic, `software_fallback` is TRUE if no hardware was
        // detected — the flag reports "no hardware present" verbatim.
        assert!(spec.software_fallback);
    }

    // --- Empty detection returns typed error ------------------------------

    #[test]
    fn empty_detection_returns_typed_error_never_panic() {
        for kind in [
            HardwareKind::Rk3588,
            HardwareKind::N100,
            HardwareKind::Jetson,
            HardwareKind::Generic,
        ] {
            for codec in [DecoderCodec::H264, DecoderCodec::H265, DecoderCodec::Mjpeg] {
                let err = select_decoder(codec, &[], kind).expect_err("empty must error");
                assert_eq!(err, DecoderSelectionError::NoCandidates { codec });
            }
        }
    }

    // --- Hardware-over-software ranking ----------------------------------

    #[test]
    fn hardware_beats_software_when_neither_is_in_hint() {
        // Neither of these two factories is in the RK3588 hint list. The
        // fallthrough ranking MUST still pick the hardware one.
        let detected = [
            sw("some_software_dec"),
            DetectedDecoder::new("bogus_hardware_dec", DecoderClass::Hardware, RANK_MARGINAL),
        ];
        let spec = select_decoder(DecoderCodec::H264, &detected, HardwareKind::Generic)
            .expect("candidates present");
        assert_eq!(spec.element, "bogus_hardware_dec");
        assert_eq!(spec.class, DecoderClass::Hardware);
        assert!(!spec.software_fallback);
    }

    #[test]
    fn rank_breaks_tie_within_same_class_when_no_hint_match() {
        // Two software factories, neither in the hint. Higher rank wins.
        let detected = [
            DetectedDecoder::new("low_rank_sw", DecoderClass::Software, RANK_MARGINAL),
            DetectedDecoder::new("high_rank_sw", DecoderClass::Software, RANK_PRIMARY),
        ];
        let spec = select_decoder(DecoderCodec::H264, &detected, HardwareKind::Generic)
            .expect("candidates present");
        assert_eq!(spec.element, "high_rank_sw");
    }

    // --- Hint never phantom-selects (LINCHPIN INVARIANT) ------------------

    /// The RK3588 hint names `mppvideodec` and `v4l2slh264dec` first, but the
    /// detected set contains NEITHER — only `avdec_h264`. The selection MUST
    /// fall through to `avdec_h264` (which IS in the hint's software floor
    /// AND in the detected set) — never panic, never return a phantom
    /// `mppvideodec`, never crash.
    #[test]
    fn rk3588_hint_never_phantom_selects_when_only_software_is_detected() {
        let error = select_decoder(
            DecoderCodec::H264,
            &[sw("avdec_h264")],
            HardwareKind::Rk3588,
        )
        .expect_err("software is not a permitted RK3588 candidate");
        assert_eq!(
            error,
            DecoderSelectionError::NoCandidates {
                codec: DecoderCodec::H264
            }
        );
    }

    /// Even more adversarial: the detection set has ONLY a software decoder
    /// that is not in the hint at all (a hypothetical third-party plugin).
    /// The hint's hardware entries must be skipped, the hint's software
    /// entries must also be skipped (not detected), and the fallthrough
    /// ranking must pick the sole candidate — never a phantom.
    #[test]
    fn hint_skips_when_no_hint_entry_is_detected() {
        let detected = [sw("thirdparty_h264dec")];
        let spec = select_decoder(DecoderCodec::H264, &detected, HardwareKind::Generic)
            .expect("thirdparty detected");
        assert_eq!(spec.element, "thirdparty_h264dec");
        assert!(spec.software_fallback);
    }

    // --- Per-platform matrix ---------------------------------------------

    #[test]
    fn n100_h264_qsv_beats_va_when_both_detected() {
        let spec = select_decoder(
            DecoderCodec::H264,
            &[hw("vah264dec"), hw("qsvh264dec")],
            HardwareKind::N100,
        )
        .expect("both detected");
        assert_eq!(spec.element, "qsvh264dec");
    }

    #[test]
    fn n100_h265_qsv_beats_va_when_both_detected() {
        let spec = select_decoder(
            DecoderCodec::H265,
            &[hw("vah265dec"), hw("qsvh265dec")],
            HardwareKind::N100,
        )
        .expect("both detected");
        assert_eq!(spec.element, "qsvh265dec");
    }

    #[test]
    fn jetson_h264_picks_nvv4l2decoder() {
        let spec = select_decoder(
            DecoderCodec::H264,
            &[hw("nvv4l2decoder")],
            HardwareKind::Jetson,
        )
        .expect("nv detected");
        assert_eq!(spec.element, "nvv4l2decoder");
    }

    #[test]
    fn jetson_h265_picks_nvv4l2decoder() {
        // Jetson exposes ONE `nvv4l2decoder` that handles both codecs (codec
        // is inferred from caps upstream); the hint entry is shared.
        let spec = select_decoder(
            DecoderCodec::H265,
            &[hw("nvv4l2decoder")],
            HardwareKind::Jetson,
        )
        .expect("nv detected");
        assert_eq!(spec.element, "nvv4l2decoder");
    }

    #[test]
    fn generic_h264_picks_avdec() {
        let spec = select_decoder(
            DecoderCodec::H264,
            &[sw("avdec_h264")],
            HardwareKind::Generic,
        )
        .expect("avdec detected");
        assert_eq!(spec.element, "avdec_h264");
    }

    #[test]
    fn generic_h264_openh264_only_falls_back_to_openh264() {
        // Uncommon but supported: only `openh264dec` present. It is second in
        // the Generic hint, and there's no `avdec_h264` — hint should pick
        // `openh264dec` (its second entry).
        let spec = select_decoder(
            DecoderCodec::H264,
            &[sw("openh264dec")],
            HardwareKind::Generic,
        )
        .expect("openh264 detected");
        assert_eq!(spec.element, "openh264dec");
    }

    // --- MJPEG selection paths -------------------------------------------

    #[test]
    fn rk3588_mjpeg_prefers_mppjpegdec() {
        let spec = select_decoder(
            DecoderCodec::Mjpeg,
            &[hw("mppjpegdec"), sw("jpegdec")],
            HardwareKind::Rk3588,
        )
        .expect("both detected");
        assert_eq!(spec.element, "mppjpegdec");
    }

    #[test]
    fn n100_mjpeg_prefers_vajpegdec() {
        let spec = select_decoder(
            DecoderCodec::Mjpeg,
            &[hw("vajpegdec"), sw("jpegdec")],
            HardwareKind::N100,
        )
        .expect("both detected");
        assert_eq!(spec.element, "vajpegdec");
    }

    #[test]
    fn jetson_mjpeg_uses_software_jpegdec() {
        // Jetson has no hardware MJPEG decoder in the standard build — the
        // hint is `jpegdec`. software_fallback is TRUE (no hardware detected).
        let spec = select_decoder(DecoderCodec::Mjpeg, &[sw("jpegdec")], HardwareKind::Jetson)
            .expect("jpegdec detected");
        assert_eq!(spec.element, "jpegdec");
        assert!(spec.software_fallback);
    }

    #[test]
    fn generic_mjpeg_uses_jpegdec() {
        let spec = select_decoder(DecoderCodec::Mjpeg, &[sw("jpegdec")], HardwareKind::Generic)
            .expect("jpegdec detected");
        assert_eq!(spec.element, "jpegdec");
    }

    // --- sink_caps() ------------------------------------------------------

    #[test]
    fn sink_caps_returns_the_gstreamer_caps_string() {
        assert_eq!(DecoderCodec::H264.sink_caps(), "video/x-h264");
        assert_eq!(DecoderCodec::H265.sink_caps(), "video/x-h265");
        assert_eq!(DecoderCodec::Mjpeg.sink_caps(), "image/jpeg");
    }

    // --- preference_hint() sanity ----------------------------------------

    #[test]
    fn every_platform_hint_is_non_empty() {
        for kind in [
            HardwareKind::Rk3588,
            HardwareKind::N100,
            HardwareKind::Jetson,
            HardwareKind::Generic,
        ] {
            for codec in [DecoderCodec::H264, DecoderCodec::H265, DecoderCodec::Mjpeg] {
                assert!(
                    !preference_hint(codec, kind).is_empty(),
                    "{kind:?}/{codec:?} hint must have at least one entry",
                );
            }
        }
    }

    #[test]
    fn rk3588_h264_hint_contains_only_mppvideodec() {
        let hint = preference_hint(DecoderCodec::H264, HardwareKind::Rk3588);
        assert_eq!(hint, &["mppvideodec"]);
    }

    #[test]
    fn jetson_hint_uses_nvv4l2decoder_element_name() {
        // Lock the element name — codebase-wide reference is
        // cerastream-core/src/graph/builder.rs (nvv4l2decoder) and
        // docs/notes/hardware-validation.md.
        assert_eq!(
            preference_hint(DecoderCodec::H264, HardwareKind::Jetson)[0],
            "nvv4l2decoder"
        );
        assert_eq!(
            preference_hint(DecoderCodec::H265, HardwareKind::Jetson)[0],
            "nvv4l2decoder"
        );
    }

    // --- Grep-gate: NO kernel-version reads in the selection path --------

    /// Selection MUST NOT read kernel version — the GStreamer registry is the
    /// source of truth for capability. This grep-style test locks the module
    /// against future drift: any kernel-version probe or literal version
    /// string added here fails CI.
    ///
    /// The scan is limited to the pre-`#[cfg(test)]` region because this test
    /// itself legitimately names the banned tokens as string literals to
    /// grep-gate them.
    #[test]
    fn selection_module_never_reads_kernel_version() {
        let full_source = include_str!("decoder_selection.rs");
        let (production, _tests) = full_source
            .split_once("#[cfg(test)]")
            .expect("test-module marker present");
        // Symbols/paths that would imply a kernel-version read.
        for banned in [
            "uname",
            "utsname",
            "/proc/version",
            "kernel_version",
            "KernelVersion",
            "KERNEL_VERSION",
            "os_release",
            "OsRelease",
            "sys_info",
            "sysinfo::",
            "nix::sys",
            "libc::uname",
        ] {
            assert!(
                !production.contains(banned),
                "decoder_selection.rs (production region) must not encode kernel-version selection (found: {banned:?})",
            );
        }
    }

    /// The DISPLAY of `DecoderSelectionError` must not accidentally leak a
    /// panic or debug-format placeholder.
    #[test]
    fn no_candidates_display_is_informative() {
        let err = DecoderSelectionError::NoCandidates {
            codec: DecoderCodec::H265,
        };
        let msg = err.to_string();
        assert!(msg.contains("H265"), "display should name the codec: {msg}");
        assert!(
            msg.contains("decoder"),
            "display should mention decoders: {msg}"
        );
    }
}
