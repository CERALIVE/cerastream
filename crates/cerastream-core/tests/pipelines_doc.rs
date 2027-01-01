use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, GraphError, Overrides, PlatformProfile, Resolution,
    SourceKind, VideoCodec,
};

mod catalog;
mod launch;

#[test]
fn pipelines_doc() {
    let mut text = String::from(
        "# Pipeline shapes\n\n\
Generated from the real `graph::build` GraphSpec, not hand-maintained launch recipes.\n\
Regenerate with `REGENERATE=1 cargo test -p cerastream-core --test pipelines_doc`.\n\
Default test mode requires byte-identical output. Each one-liner is followed by\n\
the lossless production `render_launch_string` dump (roles, properties and links).\n\n\
All examples request 1920×1080 at 60 fps, AAC output, and overlay enabled.\n\
RK3588 capture examples supply explicit representative devices; omitted devices\n\
must resolve through a probe or fail typed. Legacy profiles retain their defaults.\n\
These are single-source builder shapes, not a dump of an active switching or\n\
composition session. Runtime adds its switch, preview and transport boundaries.\n\
The historical SRT builder endpoint is UDP loopback; the live engine pulls\n\
MediaMTX through srtsrc. Ingest audio is AAC; output Opus is separately selectable.\n\
HDMI current-format negotiation can bypass conversion for exact-target NV12;\n\
see [HDMI negotiation](notes/hdmirx-negotiation.md).\n\n\
PipeWire capture streams join `node.group=(string)pipewire.dummy` through the shared\n\
source constructor, including program inputs and the idle meter. Program streams also set\n\
`node.dont-fallback` and `node.dont-move`: a missing microphone ends the stream.\n\
The runtime capture bridge is `pipewiresrc -> normalize -> appsink` feeding a stable\n\
live, time-format `appsrc` in the program graph. Both pipelines share the system\n\
monotonic clock and base time. The bridge corrects impossibly new PipeWire PTS\n\
and reports capture latency. The 100 ms queue drops audio more than 20 ms late\n\
relative to that latency.\n\
The isolated host harness requires sample age <=100 ms after a five-second delayed\n\
start and <=50 ms throughout sixty seconds of steady delivery. Physical-device\n\
drift qualification remains separate. Signed pad-offset delay stays unchanged.\n\n\
The runtime ALSA program leg disables source clock provision and native skew slaving.\n\
It normalizes to F32LE/48 kHz/stereo, relabels the input rate in integer Hz through\n\
capssetter, then resamples back to the fixed format in the in-process element\n\
cerastreamdriftresample, before the device/silence switch.\n\
The program keeps its system clock. The adapter removes driver PTS and DTS before\n\
normalization. Output time follows delivered PCM frames. See [ALSA clock notes](notes/alsa-drift.md)\n\
for the controller, measured limits and separate hardware qualification.\n\n\
## Runtime hooks\n\n\
| BELABOX hook | Builder element name | Typed role |\n\
| --- | --- | --- |\n\
| venc_bps | venc_bps (MPP/Jetson), venc_kbps (QSV/software) | Encoder |\n\
| overlay | overlay | Overlay |\n\
| v_delay | v_delay | VideoDelay |\n\
| a_delay | a_delay | AudioDelay |\n\n\
Hooks are absent when a shape does not carry the corresponding role. MPP's\n\
`venc_bps` is an instance name; its runtime property is `bitrate` in bits/second.\n\n",
    );
    let mut count = 0;
    for platform in [
        PlatformProfile::Rk3588,
        PlatformProfile::Generic,
        PlatformProfile::N100,
        PlatformProfile::Jetson,
    ] {
        text.push_str(&format!("## {}\n\n", platform.as_str()));
        for source in [
            SourceKind::Camlink,
            SourceKind::Hdmi,
            SourceKind::V4lMjpeg,
            SourceKind::UsbMjpeg,
            SourceKind::LibuvcH264,
            SourceKind::UvcH265,
            SourceKind::RtmpLocalhost,
            SourceKind::SrtPort4000,
            SourceKind::TestPattern,
            SourceKind::Decklink,
            SourceKind::AudioOnly,
        ] {
            for video in [VideoCodec::X264, VideoCodec::H264, VideoCodec::H265] {
                let mut overrides = Overrides {
                    resolution: Some(Resolution::P1080),
                    framerate: Some(Framerate::F60),
                    ..Overrides::default()
                };
                if platform == PlatformProfile::Rk3588 {
                    catalog::historic_devices(source, &mut overrides);
                    if overrides.video_device.is_some() {
                        overrides.video_device = Some("/dev/video7".into());
                    }
                    if overrides.audio_device.is_some() {
                        overrides.audio_device = Some("hw:CARD=capture".into());
                    }
                }
                match graph::build(
                    platform,
                    source,
                    EncodeSpec::new(video, AudioCodec::Aac),
                    &overrides,
                ) {
                    Ok(graph) => {
                        assert_eq!(
                            launch::parse_launch(&catalog::launch_line(&graph)).signature(),
                            graph.signature()
                        );
                        count += 1;
                        text.push_str(&format!("### {} / {video:?}\n\n```text\n{}\n```\n\n<details>\n<summary>Exact builder graph</summary>\n\n```text\n{}```\n\n</details>\n\n",
                            source.as_str(), catalog::launch_line(&graph), graph::render_launch_string(&graph)));
                    }
                    Err(
                        GraphError::UnsupportedSource { .. }
                        | GraphError::SoftwarePixelPathRejected { .. },
                    ) => {}
                    Err(error) => panic!(
                        "unexpected build refusal {platform:?}/{source:?}/{video:?}: {error}"
                    ),
                }
            }
        }
    }
    text.push_str(&format!("Generated shapes: {count}.\n"));
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/PIPELINES.md");
    if std::env::var("REGENERATE").as_deref() == Ok("1") {
        std::fs::write(path, text).expect("write catalog");
    } else {
        assert_eq!(
            std::fs::read_to_string(path).expect("committed catalog"),
            text,
            "pipeline catalog drift; regenerate deliberately"
        );
    }
}
