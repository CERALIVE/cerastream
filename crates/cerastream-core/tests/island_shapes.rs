use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, Overrides, PlatformProfile, Resolution, SourceKind,
    VideoCodec,
};

#[test]
fn capture_geometry_never_selects_a_different_decoder_or_converter() {
    for source in [
        SourceKind::Hdmi,
        SourceKind::LibuvcH264,
        SourceKind::UvcH265,
        SourceKind::UsbMjpeg,
        SourceKind::RtmpLocalhost,
        SourceKind::SrtPort4000,
        SourceKind::TestPattern,
    ] {
        for video in [VideoCodec::H264, VideoCodec::H265] {
            for resolution in [
                Resolution::P480,
                Resolution::P720,
                Resolution::P1080,
                Resolution::P2160,
            ] {
                for framerate in [
                    Framerate::F25,
                    Framerate::F30,
                    Framerate::F50,
                    Framerate::F5994,
                    Framerate::F60,
                ] {
                    let graph = graph::build(
                        PlatformProfile::Rk3588,
                        source,
                        EncodeSpec::new(video, AudioCodec::Aac),
                        &Overrides {
                            resolution: Some(resolution),
                            framerate: Some(framerate),
                            video_device: Some("/dev/capture-test".into()),
                            audio_device: Some("hw:CARD=capture-test".into()),
                            ..Overrides::default()
                        },
                    )
                    .unwrap();
                    let factories = graph.factories();
                    assert_eq!(factories.get("rgaconvert"), Some(&1));
                    assert!(!factories.contains_key("decodebin"));
                    assert!(!factories.contains_key("videoconvert"));
                    assert!(graph
                        .elements
                        .iter()
                        .any(|e| e.prop_value("caps")
                            == Some("video/x-raw(memory:DMABuf),format=NV12")));
                    for decoder in graph.elements.iter().filter(|e| e.factory == "mppvideodec") {
                        assert!(
                            decoder.props.is_empty(),
                            "decoder geometry must come from caps"
                        );
                    }
                    let expected = match source {
                        SourceKind::LibuvcH264
                        | SourceKind::UvcH265
                        | SourceKind::RtmpLocalhost
                        | SourceKind::SrtPort4000 => Some("mppvideodec"),
                        SourceKind::UsbMjpeg => Some("mppjpegdec"),
                        _ => None,
                    };
                    if let Some(factory) = expected {
                        assert_eq!(factories.get(factory), Some(&1));
                    }
                    if matches!(source, SourceKind::RtmpLocalhost | SourceKind::SrtPort4000) {
                        assert_eq!(factories.get("avdec_aac"), Some(&1));
                    }
                    if matches!(source, SourceKind::LibuvcH264 | SourceKind::UvcH265) {
                        let (width, height) = resolution.dims();
                        assert!(graph
                            .elements
                            .iter()
                            .filter_map(|e| e.prop_value("caps"))
                            .any(|caps| caps.contains(&format!(
                                "width={width},height={height},framerate={}",
                                framerate.fraction()
                            ))));
                    }
                }
            }
        }
    }
}
