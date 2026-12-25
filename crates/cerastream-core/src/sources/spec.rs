//! Source-leg builders, one per ingest kind.
//!
//! Each [`InputKind`] builds a [`SourceSpec`] — the ordered ingest elements, the
//! links between them, and the [`Tap`]s where the video and/or audio legs
//! continue. The specs are expressed in Task 19's [`crate::graph::spec`] types
//! (`ElementSpec`, `Role`, `Link`) and match the source legs of the golden
//! corpus verbatim, so a [`SourceSpec`] can be spliced into a
//! [`GraphSpec`] via [`SourceSpec::push_into`].
//!
//! These builders carry no switching or platform-selection policy: they describe
//! a single ingest source. The graph builder and HAL decide which one a given
//! platform/device uses.

use crate::config::AudioBackend;
use crate::graph::spec::{ElementSpec, Framerate, GraphSpec, Link, Resolution, Role};

/// Default SRT loopback ingest port — the SRT listener the on-device MediaMTX
/// gateway (`ceralive-srt-gateway`) serves. The engine's `srtsrc` dials this as a
/// CALLER; it is configurable through the `port` field of
/// [`InputKind::SrtIngest`] (engine config), defaulting here.
pub const SRT_INGEST_DEFAULT_PORT: u16 = 4001;

/// The pinned SRT `streamid` the caller presents to MediaMTX to PULL the local
/// publish path. MediaMTX maps `read:publish/live` to whatever a phone/OBS
/// published to `publish/live`, so the engine re-ingests that program.
pub const SRT_INGEST_STREAMID: &str = "read:publish/live";

/// The pinned SRT caller URI for the loopback ingest pull:
/// `srt://127.0.0.1:<port>?streamid=read:publish/live`. `mode=caller` is set as a
/// separate `srtsrc` property (not in the URI) so this string stays the exact
/// pinned contract shared with the image-building-pipeline MediaMTX gateway.
#[must_use]
pub fn srt_ingest_uri(port: u16) -> String {
    format!("srt://127.0.0.1:{port}?streamid={SRT_INGEST_STREAMID}")
}

/// An ingest source family plus the parameters that shape its element chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputKind {
    /// v4l2 HDMI capture on a fixed node (e.g. rk3588 `/dev/hdmirx`).
    HdmiV4l2 { device: String },
    /// Elgato Cam Link / raw YUY2 v4l2 capture. `device` `None` uses the v4l2
    /// default node.
    Camlink { device: Option<String> },
    /// USB MJPEG v4l2 capture.
    Mjpeg {
        device: Option<String>,
        resolution: Option<Resolution>,
        framerate: Option<Framerate>,
    },
    /// UVC hardware-H.264 camera (`libuvch264src`); `profile_high` adds
    /// `profile=high` to the caps (N100). `index`: [`crate::sources::uvc_device_selector`].
    UvcH264 {
        index: Option<String>,
        resolution: Option<Resolution>,
        framerate: Option<Framerate>,
        profile_high: bool,
    },
    /// UVC hardware-H.265 camera (same dual-codec `libuvch264src` element as
    /// [`InputKind::UvcH264`], `video/x-h265`, no `profile=high`; same `index`).
    UvcH265 {
        index: Option<String>,
        resolution: Option<Resolution>,
        framerate: Option<Framerate>,
    },
    /// RTMP ingest from a localhost publisher (`rtmpsrc ! flvdemux`).
    ///
    /// This is the frozen template render. The engine itself reads with `rtmp2src`, and
    /// `docs/notes/rtmp-srt-pull.md` says why.
    RtmpLocalhost,
    /// SRT-on-loopback re-ingest: the engine's `srtsrc` dials the on-device
    /// MediaMTX SRT gateway as a CALLER (`srtsrc ! decodebin`), pulling the pinned
    /// URI `srt://127.0.0.1:<port>?streamid=read:publish/live`. `auto-reconnect` is
    /// on and `wait-for-connection` off, so the caller keeps dialing while nobody
    /// publishes and connects when a publisher appears. Start can still time out
    /// waiting for a first frame.
    /// `srtsrc` does not wait between attempts; the engine's network leg adds that. The
    /// engine NEVER opens a listening socket (option C rejected); `decodebin`
    /// demuxes the muxed MPEG-TS A/V, so embedded audio survives the hop. Port
    /// defaults to [`SRT_INGEST_DEFAULT_PORT`].
    SrtIngest { port: u16 },
    /// `videotestsrc` colour-bars.
    TestPattern {
        resolution: Resolution,
        framerate: Framerate,
    },
    /// Audio capture through the selected backend. Callers translate the existing
    /// ALSA-card vocabulary to a live PipeWire node target before construction.
    Audio {
        device: String,
        backend: AudioBackend,
    },
}

impl InputKind {
    /// A stable tag for logs/evidence.
    #[must_use]
    pub fn tag(&self) -> &'static str {
        match self {
            InputKind::HdmiV4l2 { .. } => "hdmi_v4l2",
            InputKind::Camlink { .. } => "camlink",
            InputKind::Mjpeg { .. } => "mjpeg",
            InputKind::UvcH264 { .. } => "uvc_h264",
            InputKind::UvcH265 { .. } => "uvc_h265",
            InputKind::RtmpLocalhost => "rtmp_localhost",
            InputKind::SrtIngest { .. } => "srt_ingest",
            InputKind::TestPattern { .. } => "test_pattern",
            InputKind::Audio { .. } => "audio",
        }
    }
}

/// Where a downstream leg links from: an element index (local to the
/// [`SourceSpec`]) and an optional named source pad (`demux.video`, dynamic
/// `decodebin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tap {
    pub element: usize,
    pub pad: Option<String>,
}

impl Tap {
    fn at(element: usize) -> Self {
        Self { element, pad: None }
    }

    fn pad(element: usize, pad: &str) -> Self {
        Self {
            element,
            pad: Some(pad.to_string()),
        }
    }
}

/// A built ingest source leg: its elements, internal links, and the video/audio
/// taps the rest of the graph continues from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpec {
    pub kind: InputKind,
    pub elements: Vec<ElementSpec>,
    pub links: Vec<Link>,
    pub video: Option<Tap>,
    pub audio: Option<Tap>,
}

impl SourceSpec {
    /// Build the source leg for `kind`.
    #[must_use]
    pub fn build(kind: InputKind) -> Self {
        Self::build_camera(kind, None)
    }

    #[must_use]
    pub fn build_camera(kind: InputKind, mode: Option<CameraMode>) -> Self {
        match &kind {
            InputKind::HdmiV4l2 { device } => {
                let src = ElementSpec::new("v4l2src")
                    .prop("device", device.clone())
                    .with_role(Role::VideoSource);
                Self::single_video(kind.clone(), src)
            }
            InputKind::Camlink { device } => {
                let mut src = ElementSpec::new("v4l2src").with_role(Role::VideoSource);
                if let Some(dev) = device {
                    src = src.prop("device", dev.clone());
                }
                Self::single_video(kind.clone(), src)
            }
            InputKind::Mjpeg {
                device,
                resolution,
                framerate,
            } => {
                let mut src = ElementSpec::new("v4l2src").with_role(Role::VideoSource);
                if let Some(dev) = device {
                    src = src.prop("device", dev.clone());
                }
                let caps = ElementSpec::caps(&mode.map_or_else(
                    || jpeg_caps(*resolution, *framerate),
                    |m| m.caps("image/jpeg"),
                ));
                Self {
                    kind: kind.clone(),
                    elements: vec![src, caps],
                    links: vec![link(0, 1)],
                    video: Some(Tap::at(1)),
                    audio: None,
                }
            }
            InputKind::UvcH264 {
                index,
                resolution,
                framerate,
                profile_high,
            } => {
                let mut src = ElementSpec::new("libuvch264src").with_role(Role::VideoSource);
                if let Some(i) = index {
                    src = src.prop("index", i.clone());
                }
                match mode
                    .map(|m| m.caps("video/x-h264"))
                    .or_else(|| h264_caps(*resolution, *framerate, *profile_high))
                {
                    Some(caps) => Self {
                        kind: kind.clone(),
                        elements: vec![src, ElementSpec::caps(&caps)],
                        links: vec![link(0, 1)],
                        video: Some(Tap::at(1)),
                        audio: None,
                    },
                    None => Self::single_video(kind.clone(), src),
                }
            }
            InputKind::UvcH265 {
                index,
                resolution,
                framerate,
            } => {
                let mut src = ElementSpec::new("libuvch264src").with_role(Role::VideoSource);
                if let Some(i) = index {
                    src = src.prop("index", i.clone());
                }
                match mode
                    .map(|m| m.caps("video/x-h265"))
                    .or_else(|| h265_caps(*resolution, *framerate))
                {
                    Some(caps) => Self {
                        kind: kind.clone(),
                        elements: vec![src, ElementSpec::caps(&caps)],
                        links: vec![link(0, 1)],
                        video: Some(Tap::at(1)),
                        audio: None,
                    },
                    None => Self::single_video(kind.clone(), src),
                }
            }
            InputKind::RtmpLocalhost => {
                let src = ElementSpec::new("rtmpsrc")
                    .prop("location", "rtmp://127.0.0.1/publish/live")
                    .with_role(Role::VideoSource);
                let demux = ElementSpec::new("flvdemux").named("demux", Role::Demux);
                Self {
                    kind: kind.clone(),
                    elements: vec![src, demux],
                    links: vec![link(0, 1)],
                    video: Some(Tap::pad(1, "video")),
                    audio: Some(Tap::pad(1, "audio")),
                }
            }
            InputKind::SrtIngest { port } => {
                let src = ElementSpec::new("srtsrc")
                    .prop("uri", srt_ingest_uri(*port))
                    .prop("mode", "caller")
                    .prop("auto-reconnect", "true")
                    .prop("wait-for-connection", "false")
                    .with_role(Role::VideoSource);
                let decode = ElementSpec::new("decodebin").named("decode", Role::Decode);
                Self {
                    kind: kind.clone(),
                    elements: vec![src, decode],
                    links: vec![link(0, 1)],
                    video: Some(Tap::at(1)),
                    audio: Some(Tap::at(1)),
                }
            }
            InputKind::TestPattern {
                resolution,
                framerate,
            } => {
                let (w, h) = resolution.dims();
                let src = ElementSpec::new("videotestsrc").with_role(Role::VideoSource);
                let caps = ElementSpec::caps(&format!(
                    "video/x-raw,width={w},height={h},framerate={}",
                    framerate.fraction()
                ));
                // Pipeline-DEFAULT audio: a live, muted-safe (silent) sine tone so
                // the source's advertised `supports_audio: true` is truthful. An
                // explicit ALSA `asrc` still overrides it — `plan_audio_switch`
                // routes a configured `audio.device` to `alsasrc` instead.
                let tone = ElementSpec::new("audiotestsrc")
                    .prop("is-live", "true")
                    .prop("wave", "sine")
                    .prop("volume", "0")
                    .with_role(Role::AudioSource);
                let convert = ElementSpec::new("audioconvert");
                let audio_caps = ElementSpec::caps("audio/x-raw,channels=2,rate=48000");
                Self {
                    kind: kind.clone(),
                    elements: vec![src, caps, tone, convert, audio_caps],
                    links: vec![link(0, 1), link(2, 3), link(3, 4)],
                    video: Some(Tap::at(1)),
                    audio: Some(Tap::at(4)),
                }
            }
            InputKind::Audio { device, backend } => {
                let src = audio_capture_source(*backend, device);
                Self {
                    kind: kind.clone(),
                    elements: vec![src],
                    links: Vec::new(),
                    video: None,
                    audio: Some(Tap::at(0)),
                }
            }
        }
    }

    /// A single-element video source whose tap is element 0.
    fn single_video(kind: InputKind, src: ElementSpec) -> Self {
        Self {
            kind,
            elements: vec![src],
            links: Vec::new(),
            video: Some(Tap::at(0)),
            audio: None,
        }
    }

    /// The head (gst source) element.
    #[must_use]
    pub fn head(&self) -> &ElementSpec {
        &self.elements[0]
    }

    /// The element factories in order.
    #[must_use]
    pub fn factories(&self) -> Vec<&str> {
        self.elements.iter().map(|e| e.factory.as_str()).collect()
    }

    /// Append this source leg to `graph`, returning the global taps. Internal
    /// links are remapped to the graph's element indices, so the spec composes
    /// with the rest of a [`GraphSpec`] (Task 19) unchanged.
    pub fn push_into(&self, graph: &mut GraphSpec) -> SpliceTaps {
        let base = graph.elements.len();
        for e in &self.elements {
            graph.elements.push(e.clone());
        }
        for l in &self.links {
            graph.links.push(Link {
                from: base + l.from,
                from_pad: l.from_pad.clone(),
                to: base + l.to,
                to_pad: l.to_pad.clone(),
            });
        }
        SpliceTaps {
            video: self.video.as_ref().map(|t| global_tap(t, base)),
            audio: self.audio.as_ref().map(|t| global_tap(t, base)),
        }
    }
}

/// Stream properties that keep a PipeWire stream on its `target.object`. In WirePlumber
/// 0.5.8 (the image's) to 0.5.21, `linking/find-defined-target.lua` otherwise lets a
/// missing target fall through to the default source, and lets metadata replace the
/// target; with these, a missing target is an error and the stream is destroyed.
/// `node.dont-reconnect` is not ours to set or omit: `pipewiresrc` 1.4.2 (the image's)
/// always connects with `PW_STREAM_FLAG_DONT_RECONNECT`, which `pw_stream` turns into
/// that property. With it, 0.5.8 `linking/prepare-link.lua` never links a handled stream
/// again and reports nothing, so if the target is back before the policy looks, the
/// stream stays silent until its owner opens a new one.
pub(crate) const PINNED_STREAM_PROPERTIES: &str =
    ",node.dont-fallback=(string)true,node.dont-move=(string)true";

/// Build the backend-specific capture source from an already-resolved target, which it
/// never leaves for another input.
/// Persisted-selection translation lives in [`super::pw_identity`].
#[must_use]
pub fn audio_capture_source(backend: AudioBackend, target: &str) -> ElementSpec {
    match backend {
        AudioBackend::Alsa => ElementSpec::new("alsasrc").prop("device", target),
        AudioBackend::Pipewire => ElementSpec::new("pipewiresrc")
            .prop("target-object", target)
            .prop(
                "stream-properties",
                format!("props,node.group=(string)pipewire.dummy{PINNED_STREAM_PROPERTIES}"),
            ),
    }
    .with_role(Role::AudioSource)
}

/// Taps remapped to a [`GraphSpec`]'s global element indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceTaps {
    pub video: Option<Tap>,
    pub audio: Option<Tap>,
}

fn global_tap(t: &Tap, base: usize) -> Tap {
    Tap {
        element: base + t.element,
        pad: t.pad.clone(),
    }
}

fn link(from: usize, to: usize) -> Link {
    Link {
        from,
        from_pad: None,
        to,
        to_pad: None,
    }
}

/// An advertised tuple, independent of the program resolution ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraMode {
    pub size: (u32, u32),
    pub rate: (u32, u32),
}

impl CameraMode {
    fn caps(self, media: &str) -> String {
        let (w, h) = self.size;
        let (n, d) = self.rate;
        format!("{media},width={w},height={h},framerate={n}/{d}")
    }

    #[must_use]
    pub fn fps(self) -> f64 {
        f64::from(self.rate.0) / f64::from(self.rate.1)
    }
}

/// `image/jpeg[,width=…,height=…][,framerate=…]` — the corpus MJPEG caps form.
fn jpeg_caps(res: Option<Resolution>, fps: Option<Framerate>) -> String {
    let mut caps = String::from("image/jpeg");
    if let Some(res) = res {
        let (w, h) = res.dims();
        caps.push_str(&format!(",width={w},height={h}"));
    }
    if let Some(fps) = fps {
        caps.push_str(&format!(",framerate={}", fps.fraction()));
    }
    caps
}

/// `video/x-h264[,width=…,height=…][,framerate=…][,profile=high]`. `None` when
/// neither dimensions nor frame rate constrain it (bare `libuvch264src`).
fn h264_caps(
    res: Option<Resolution>,
    fps: Option<Framerate>,
    profile_high: bool,
) -> Option<String> {
    if res.is_none() && fps.is_none() {
        return None;
    }
    let mut caps = String::from("video/x-h264");
    if let Some(res) = res {
        let (w, h) = res.dims();
        caps.push_str(&format!(",width={w},height={h}"));
    }
    if let Some(fps) = fps {
        caps.push_str(&format!(",framerate={}", fps.fraction()));
    }
    if profile_high {
        caps.push_str(",profile=high");
    }
    Some(caps)
}

/// `video/x-h265[,width=…,height=…][,framerate=…]`. `None` when neither
/// dimensions nor frame rate constrain it (bare `libuvch264src`). HEVC has no
/// `profile=high` analogue in the corpus caps form.
fn h265_caps(res: Option<Resolution>, fps: Option<Framerate>) -> Option<String> {
    if res.is_none() && fps.is_none() {
        return None;
    }
    let mut caps = String::from("video/x-h265");
    if let Some(res) = res {
        let (w, h) = res.dims();
        caps.push_str(&format!(",width={w},height={h}"));
    }
    if let Some(fps) = fps {
        caps.push_str(&format!(",framerate={}", fps.fraction()));
    }
    Some(caps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdmi_v4l2_is_v4l2src_on_fixed_node() {
        let s = SourceSpec::build(InputKind::HdmiV4l2 {
            device: "/dev/hdmirx".into(),
        });
        assert_eq!(s.factories(), vec!["v4l2src"]);
        assert_eq!(s.head().role, Some(Role::VideoSource));
        assert_eq!(s.head().prop_value("device"), Some("/dev/hdmirx"));
        assert_eq!(s.video, Some(Tap::at(0)));
        assert_eq!(s.audio, None);
    }

    #[test]
    fn camlink_is_bare_v4l2src() {
        let s = SourceSpec::build(InputKind::Camlink { device: None });
        assert_eq!(s.factories(), vec!["v4l2src"]);
        assert_eq!(s.head().prop_value("device"), None);
        assert_eq!(s.head().role, Some(Role::VideoSource));
    }

    #[test]
    fn mjpeg_emits_jpeg_capsfilter_matching_corpus() {
        let s = SourceSpec::build(InputKind::Mjpeg {
            device: Some("/dev/usb_capture".into()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
        });
        assert_eq!(s.factories(), vec!["v4l2src", "capsfilter"]);
        assert_eq!(s.head().prop_value("device"), Some("/dev/usb_capture"));
        assert_eq!(
            s.elements[1].prop_value("caps"),
            Some("image/jpeg,width=1920,height=1080,framerate=30/1")
        );
        assert_eq!(s.video, Some(Tap::at(1)));
    }

    #[test]
    fn uvc_h264_negotiates_h264_caps_with_optional_profile() {
        let plain = SourceSpec::build(InputKind::UvcH264 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P720),
            framerate: Some(Framerate::F30),
            profile_high: false,
        });
        assert_eq!(plain.factories(), vec!["libuvch264src", "capsfilter"]);
        assert_eq!(plain.head().prop_value("index"), Some("0"));
        assert_eq!(
            plain.elements[1].prop_value("caps"),
            Some("video/x-h264,width=1280,height=720,framerate=30/1")
        );

        let high = SourceSpec::build(InputKind::UvcH264 {
            index: None,
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
            profile_high: true,
        });
        assert_eq!(
            high.elements[1].prop_value("caps"),
            Some("video/x-h264,width=1920,height=1080,framerate=30/1,profile=high")
        );
    }

    #[test]
    fn uvc_h264_without_constraints_is_bare_source() {
        let s = SourceSpec::build(InputKind::UvcH264 {
            index: None,
            resolution: None,
            framerate: None,
            profile_high: false,
        });
        assert_eq!(s.factories(), vec!["libuvch264src"]);
        assert_eq!(s.video, Some(Tap::at(0)));
    }

    #[test]
    fn uvc_h265_caps_emits_h265_media_type() {
        let s = SourceSpec::build(InputKind::UvcH265 {
            index: Some("0".to_string()),
            resolution: Some(Resolution::P1080),
            framerate: Some(Framerate::F30),
        });
        assert_eq!(s.factories(), vec!["libuvch264src", "capsfilter"]);
        assert_eq!(s.head().prop_value("index"), Some("0"));
        let caps = s.elements[1].prop_value("caps").expect("caps present");
        assert!(
            caps.starts_with("video/x-h265"),
            "must be H.265 caps: {caps}"
        );
        assert!(
            !caps.contains("profile=high"),
            "no HEVC profile=high: {caps}"
        );
        assert_eq!(caps, "video/x-h265,width=1920,height=1080,framerate=30/1");

        assert_eq!(
            h265_caps(Some(Resolution::P720), Some(Framerate::F30)).as_deref(),
            Some("video/x-h265,width=1280,height=720,framerate=30/1")
        );
        assert_eq!(h265_caps(None, None), None);
    }

    #[test]
    fn uvc_h265_tag_is_uvc_h265() {
        let kind = InputKind::UvcH265 {
            index: None,
            resolution: None,
            framerate: None,
        };
        assert_eq!(kind.tag(), "uvc_h265");
    }

    #[test]
    fn uvc_h265_without_constraints_is_bare_source() {
        let s = SourceSpec::build(InputKind::UvcH265 {
            index: None,
            resolution: None,
            framerate: None,
        });
        assert_eq!(s.factories(), vec!["libuvch264src"]);
        assert_eq!(s.video, Some(Tap::at(0)));
        assert_eq!(s.audio, None);
    }

    #[test]
    fn rtmp_localhost_demuxes_to_named_av_pads() {
        let s = SourceSpec::build(InputKind::RtmpLocalhost);
        assert_eq!(s.factories(), vec!["rtmpsrc", "flvdemux"]);
        assert_eq!(
            s.head().prop_value("location"),
            Some("rtmp://127.0.0.1/publish/live")
        );
        assert_eq!(s.video, Some(Tap::pad(1, "video")));
        assert_eq!(s.audio, Some(Tap::pad(1, "audio")));
    }

    #[test]
    fn srt_ingest_is_loopback_srtsrc_caller_into_decodebin() {
        let s = SourceSpec::build(InputKind::SrtIngest {
            port: SRT_INGEST_DEFAULT_PORT,
        });
        assert_eq!(s.factories(), vec!["srtsrc", "decodebin"]);
        assert_eq!(
            s.head().prop_value("uri"),
            Some("srt://127.0.0.1:4001?streamid=read:publish/live")
        );
        assert_eq!(s.head().prop_value("mode"), Some("caller"));
        assert_eq!(s.head().prop_value("auto-reconnect"), Some("true"));
        assert_eq!(s.head().prop_value("wait-for-connection"), Some("false"));
        assert_eq!(s.head().role, Some(Role::VideoSource));
        assert_eq!(s.video, Some(Tap::at(1)));
        // The `decodebin` demux keeps an audio tap: embedded MPEG-TS audio from the
        // publisher survives the pull into the engine's audio path (todo 21 routing).
        assert_eq!(s.audio, Some(Tap::at(1)));
    }

    #[test]
    fn srt_ingest_uri_honors_configured_port() {
        assert_eq!(
            srt_ingest_uri(9999),
            "srt://127.0.0.1:9999?streamid=read:publish/live"
        );
        let s = SourceSpec::build(InputKind::SrtIngest { port: 7001 });
        assert_eq!(
            s.head().prop_value("uri"),
            Some("srt://127.0.0.1:7001?streamid=read:publish/live")
        );
    }

    #[test]
    fn test_pattern_caps_carry_dims_and_framerate() {
        let s = SourceSpec::build(InputKind::TestPattern {
            resolution: Resolution::P1080,
            framerate: Framerate::F30,
        });
        assert_eq!(
            s.factories(),
            vec![
                "videotestsrc",
                "capsfilter",
                "audiotestsrc",
                "audioconvert",
                "capsfilter"
            ]
        );
        assert_eq!(
            s.elements[1].prop_value("caps"),
            Some("video/x-raw,width=1920,height=1080,framerate=30/1")
        );
        assert_eq!(s.video, Some(Tap::at(1)));
    }

    #[test]
    fn test_pattern_taps_a_muted_safe_audiotestsrc_default_tone() {
        let s = SourceSpec::build(InputKind::TestPattern {
            resolution: Resolution::P1080,
            framerate: Framerate::F30,
        });
        assert_eq!(
            s.audio,
            Some(Tap::at(4)),
            "the test pattern taps its default audio leg's normalized tail"
        );
        let tone = &s.elements[2];
        assert_eq!(tone.factory, "audiotestsrc");
        assert_eq!(tone.role, Some(Role::AudioSource));
        assert_eq!(tone.prop_value("is-live"), Some("true"));
        assert_eq!(tone.prop_value("wave"), Some("sine"));
        assert_eq!(tone.prop_value("volume"), Some("0"));
        assert_eq!(s.elements[3].factory, "audioconvert");
        assert_eq!(
            s.elements[4].prop_value("caps"),
            Some("audio/x-raw,channels=2,rate=48000")
        );
        assert!(s.links.contains(&link(2, 3)) && s.links.contains(&link(3, 4)));
    }

    #[test]
    fn audio_maps_alsa_device_and_taps_audio() {
        let s = SourceSpec::build(InputKind::Audio {
            device: "hw:2".into(),
            backend: crate::config::AudioBackend::Alsa,
        });
        assert_eq!(s.factories(), vec!["alsasrc"]);
        assert_eq!(s.head().prop_value("device"), Some("hw:2"));
        assert_eq!(s.head().role, Some(Role::AudioSource));
        assert_eq!(s.audio, Some(Tap::at(0)));
        assert_eq!(s.video, None);
    }

    #[test]
    fn audio_preserves_an_opaque_pcm_address() {
        let pcm = "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco";
        let s = SourceSpec::build(InputKind::Audio {
            device: pcm.to_string(),
            backend: crate::config::AudioBackend::Alsa,
        });

        assert_eq!(s.head().prop_value("device"), Some(pcm));
    }

    #[test]
    fn audio_maps_pipewire_target_object_and_taps_audio() {
        let target = "hw:CARD=DJIPocket3";
        let s = SourceSpec::build(InputKind::Audio {
            device: target.to_string(),
            backend: crate::config::AudioBackend::Pipewire,
        });

        assert_eq!(s.factories(), vec!["pipewiresrc"]);
        assert_eq!(s.head().prop_value("target-object"), Some(target));
        assert_eq!(s.head().prop_value("device"), None);
        assert_eq!(s.audio, Some(Tap::at(0)));
    }

    /// WirePlumber links a stream whose microphone is missing to the default input, and
    /// lets metadata move one, unless the stream itself forbids both.
    #[test]
    fn a_pipewire_microphone_is_never_replaced_by_another_input() {
        let source = audio_capture_source(AudioBackend::Pipewire, "alsa_input.usb-mic");

        assert_eq!(
            source.prop_value("target-object"),
            Some("alsa_input.usb-mic")
        );
        assert_eq!(
            source.prop_value("stream-properties"),
            Some(
                "props,node.group=(string)pipewire.dummy,\
                 node.dont-fallback=(string)true,node.dont-move=(string)true"
            )
        );
    }

    #[test]
    fn push_into_remaps_links_and_taps_to_global_indices() {
        let mut g = GraphSpec::new();
        // A pre-existing element so the splice base is non-zero.
        g.push(ElementSpec::new("mpegtsmux").named("mux", Role::Mux));

        let s = SourceSpec::build(InputKind::RtmpLocalhost);
        let taps = s.push_into(&mut g);

        // Source elements appended after the mux (index 0).
        assert_eq!(g.elements[1].factory, "rtmpsrc");
        assert_eq!(g.elements[2].factory, "flvdemux");
        // Internal rtmpsrc -> flvdemux link remapped to global indices.
        assert!(g
            .links
            .iter()
            .any(|l| l.from == 1 && l.to == 2 && l.from_pad.is_none()));
        assert_eq!(taps.video, Some(Tap::pad(2, "video")));
        assert_eq!(taps.audio, Some(Tap::pad(2, "audio")));
    }
}
