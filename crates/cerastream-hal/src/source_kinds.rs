//! Per-platform video-source descriptors and the VideoSource-id → [`InputKind`]
//! map.
//!
//! These tables are the engine-side source of truth for the video sources each
//! board exposes. They reproduce CeraUI's per-board `pipeline-sources.ts`
//! `SourceMeta` tables verbatim so CeraUI can delete that file and consume these
//! descriptors over IPC instead — with ONE deliberate difference: `decklink` is
//! dropped from the N100 list because the engine has no build path for it
//! ([`id_to_input_kind`] returns `None`).
//!
//! GUARDRAIL: pure static data + a `match`. No dynamic probing, no registry
//! (`docs/ARCHITECTURE.md` §8).

use cerastream_core::graph::{Framerate, Resolution};
use cerastream_core::sources::{InputKind, SRT_INGEST_DEFAULT_PORT};

use crate::types::VideoSourceDescriptor;

/// Fixed HDMI capture node (RK3588 `/dev/hdmirx`); the engine overrides it from
/// device config when a different node is in play.
///
/// The `hdmi` source id denotes the SoC's dedicated hdmirx port ONLY. A
/// USB-attached HDMI-to-USB capture dongle (RØDE HDMI-to-USB-C, Elgato Cam Link)
/// is a UVC/MJPEG device (`libuvch264` / `usb_mjpeg` / `camlink`), never `hdmi` —
/// device classification keys on the kernel driver, not the product name (see
/// `cerastream/src/engine.rs::device_capture_kind`).
const HDMI_DEFAULT_NODE: &str = "/dev/hdmirx";

/// A 1080p, audio-capable source descriptor. Every source in CeraUI's
/// `pipeline-sources.ts` is audio-capable with a `1080p` default resolution;
/// only the override flags and default framerate vary, so those are the params.
const fn kind(
    id: &'static str,
    supports_resolution_override: bool,
    supports_framerate_override: bool,
    default_framerate: u32,
) -> VideoSourceDescriptor {
    VideoSourceDescriptor {
        id,
        supports_audio: true,
        supports_resolution_override,
        supports_framerate_override,
        default_resolution: "1080p",
        default_framerate,
    }
}

/// Jetson video sources (parity with `JETSON_SOURCES`).
pub(crate) const JETSON_SOURCE_KINDS: &[VideoSourceDescriptor] = &[
    kind("camlink", true, true, 30),
    kind("libuvch264", true, true, 30),
    kind("v4l_mjpeg", true, true, 30),
    kind("rtmp", false, true, 25),
    kind("srt", false, true, 30),
    kind("test", true, true, 30),
];

/// RK3588 video sources (parity with `RK3588_SOURCES`).
pub(crate) const RK3588_SOURCE_KINDS: &[VideoSourceDescriptor] = &[
    kind("hdmi", true, true, 30),
    kind("libuvch264", true, true, 30),
    kind("usb_mjpeg", true, true, 30),
    kind("rtmp", false, true, 30),
    kind("srt", false, true, 30),
    kind("test", true, true, 30),
];

/// N100 video sources (parity with `N100_SOURCES`, minus `decklink` — no engine
/// build path).
pub(crate) const N100_SOURCE_KINDS: &[VideoSourceDescriptor] = &[
    kind("libuvch264", true, true, 30),
    kind("v4l_mjpeg", true, true, 30),
    kind("rtmp", false, true, 30),
    kind("test", true, true, 30),
];

/// Generic (software x264) video sources (parity with `GENERIC_SOURCES`).
pub(crate) const GENERIC_SOURCE_KINDS: &[VideoSourceDescriptor] = &[
    kind("camlink", false, false, 30),
    kind("v4l_mjpeg", true, true, 30),
    kind("test", true, true, 30),
];

/// Map a VideoSource id to the [`InputKind`] the engine builds for it.
///
/// The returned [`InputKind`] carries default parameters (capture node, port,
/// 1080p/30 for the test pattern); the engine overrides device/resolution/
/// framerate from the active config. `decklink` returns `None` — there is no
/// engine build path, which is why it is absent from every board table.
///
/// Both the VideoSource-id form (`rtmp`, `srt`, `test`) and the descriptive
/// engine alias (`rtmp_localhost`, `srt_ingest`, `test_pattern`) resolve to the
/// same variant, so either spelling the engine receives maps cleanly.
#[must_use]
pub fn id_to_input_kind(id: &str) -> Option<InputKind> {
    match id {
        "camlink" => Some(InputKind::Camlink { device: None }),
        "libuvch264" => Some(InputKind::UvcH264 {
            index: None,
            resolution: None,
            framerate: None,
            profile_high: false,
        }),
        "hdmi" => Some(InputKind::HdmiV4l2 {
            device: HDMI_DEFAULT_NODE.to_string(),
        }),
        "usb_mjpeg" | "v4l_mjpeg" => Some(InputKind::Mjpeg {
            device: None,
            resolution: None,
            framerate: None,
        }),
        "rtmp" | "rtmp_localhost" => Some(InputKind::RtmpLocalhost),
        "srt" | "srt_ingest" => Some(InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        }),
        "test" | "test_pattern" => Some(InputKind::TestPattern {
            resolution: Resolution::P1080,
            framerate: Framerate::F30,
        }),
        // Known-but-unbuildable: no engine source leg exists for Decklink SDI.
        "decklink" => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{Generic, Jetson, Rk3588, N100};
    use crate::types::PlatformProfile;

    fn ids(board: &[VideoSourceDescriptor]) -> Vec<&'static str> {
        board.iter().map(|d| d.id).collect()
    }

    #[test]
    fn jetson_source_ids_match_pipeline_sources() {
        assert_eq!(
            ids(Jetson.supported_source_kinds()),
            ["camlink", "libuvch264", "v4l_mjpeg", "rtmp", "srt", "test"]
        );
    }

    #[test]
    fn rk3588_source_ids_match_pipeline_sources() {
        assert_eq!(
            ids(Rk3588.supported_source_kinds()),
            ["hdmi", "libuvch264", "usb_mjpeg", "rtmp", "srt", "test"]
        );
    }

    #[test]
    fn n100_source_ids_match_pipeline_sources_minus_decklink() {
        assert_eq!(
            ids(N100.supported_source_kinds()),
            ["libuvch264", "v4l_mjpeg", "rtmp", "test"]
        );
    }

    #[test]
    fn generic_source_ids_match_pipeline_sources() {
        assert_eq!(
            ids(Generic.supported_source_kinds()),
            ["camlink", "v4l_mjpeg", "test"]
        );
    }

    #[test]
    fn no_board_offers_decklink() {
        for board in boards() {
            assert!(board.iter().all(|d| d.id != "decklink"));
        }
    }

    #[test]
    fn network_sources_advertise_supports_audio_for_embedded_audio() {
        // An RTMP/SRT publish carries its OWN muxed audio (RTMP `flvdemux` exposes
        // an audio pad; the SRT loopback re-ingest `decodebin` demuxes A/V), so a
        // network source MUST advertise supports_audio truthfully — never gate the
        // embedded audio off on a network ingest.
        for profile in [
            Jetson.supported_source_kinds(),
            Rk3588.supported_source_kinds(),
        ] {
            assert!(
                find(profile, "rtmp").supports_audio,
                "rtmp carries embedded audio"
            );
            assert!(
                find(profile, "srt").supports_audio,
                "srt carries embedded audio"
            );
        }
        // N100 offers rtmp (no srt); its rtmp must also carry embedded audio.
        assert!(find(N100.supported_source_kinds(), "rtmp").supports_audio);
    }

    #[test]
    fn jetson_rtmp_keeps_25fps_default_and_locks_resolution() {
        let rtmp = find(Jetson.supported_source_kinds(), "rtmp");
        assert_eq!(rtmp.default_framerate, 25);
        assert!(!rtmp.supports_resolution_override);
        assert!(rtmp.supports_framerate_override);
        assert!(rtmp.supports_audio);
        assert_eq!(rtmp.default_resolution, "1080p");
    }

    #[test]
    fn generic_camlink_locks_resolution_and_framerate() {
        let camlink = find(Generic.supported_source_kinds(), "camlink");
        assert!(!camlink.supports_resolution_override);
        assert!(!camlink.supports_framerate_override);
    }

    #[test]
    fn every_offered_source_is_buildable() {
        // The linchpin invariant: every id any board exposes maps to a buildable
        // InputKind. `decklink` — the one unbuildable id — is absent from every
        // board for exactly this reason.
        for board in boards() {
            for d in board {
                assert!(
                    id_to_input_kind(d.id).is_some(),
                    "source id {:?} has no InputKind",
                    d.id
                );
            }
        }
    }

    #[test]
    fn id_to_input_kind_maps_usb_and_v4l_mjpeg_to_mjpeg() {
        assert!(matches!(
            id_to_input_kind("usb_mjpeg"),
            Some(InputKind::Mjpeg { .. })
        ));
        assert!(matches!(
            id_to_input_kind("v4l_mjpeg"),
            Some(InputKind::Mjpeg { .. })
        ));
    }

    #[test]
    fn id_to_input_kind_maps_hdmi_and_libuvch264() {
        assert!(matches!(
            id_to_input_kind("hdmi"),
            Some(InputKind::HdmiV4l2 { .. })
        ));
        assert!(matches!(
            id_to_input_kind("libuvch264"),
            Some(InputKind::UvcH264 { .. })
        ));
    }

    #[test]
    fn id_to_input_kind_maps_camlink() {
        assert!(matches!(
            id_to_input_kind("camlink"),
            Some(InputKind::Camlink { .. })
        ));
    }

    #[test]
    fn id_to_input_kind_maps_rtmp_srt_test_and_their_aliases() {
        assert_eq!(id_to_input_kind("rtmp"), Some(InputKind::RtmpLocalhost));
        assert_eq!(
            id_to_input_kind("rtmp_localhost"),
            Some(InputKind::RtmpLocalhost)
        );
        assert!(matches!(
            id_to_input_kind("srt"),
            Some(InputKind::SrtIngest { .. })
        ));
        assert!(matches!(
            id_to_input_kind("srt_ingest"),
            Some(InputKind::SrtIngest { .. })
        ));
        assert!(matches!(
            id_to_input_kind("test"),
            Some(InputKind::TestPattern { .. })
        ));
        assert!(matches!(
            id_to_input_kind("test_pattern"),
            Some(InputKind::TestPattern { .. })
        ));
    }

    #[test]
    fn id_to_input_kind_returns_none_for_decklink() {
        assert_eq!(id_to_input_kind("decklink"), None);
    }

    #[test]
    fn id_to_input_kind_returns_none_for_unknown_id() {
        assert_eq!(id_to_input_kind("totally_unknown"), None);
    }

    fn boards() -> [&'static [VideoSourceDescriptor]; 4] {
        [
            Jetson.supported_source_kinds(),
            Rk3588.supported_source_kinds(),
            N100.supported_source_kinds(),
            Generic.supported_source_kinds(),
        ]
    }

    fn find(board: &'static [VideoSourceDescriptor], id: &str) -> &'static VideoSourceDescriptor {
        board
            .iter()
            .find(|d| d.id == id)
            .unwrap_or_else(|| panic!("source id {id:?} not found"))
    }
}
