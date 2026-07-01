//! The platform-neutral description of a capture→encode→mux→program-sink graph:
//! a typed element list with properties and explicit links, plus the inputs the
//! [`crate::graph::builder`] resolves into one. This is the production
//! representation — it is realized element-by-element (no `gst_parse_launch`).

use std::collections::BTreeMap;

/// Hardware platform. Mirrors the TS `PipelineBuilder` `HardwareType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlatformProfile {
    Generic,
    Jetson,
    N100,
    Rk3588,
}

impl PlatformProfile {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PlatformProfile::Generic => "generic",
            PlatformProfile::Jetson => "jetson",
            PlatformProfile::N100 => "n100",
            PlatformProfile::Rk3588 => "rk3588",
        }
    }
}

/// Capture/ingest source family. Covers every source the TS `PipelineBuilder`
/// lists across all four platform builders, plus the standalone `AudioOnly`
/// program present in the corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    /// Elgato Cam Link / raw YUY2 capture (`v4l2src`, raw).
    Camlink,
    /// HDMI capture on `/dev/hdmirx` (`v4l2src`, raw).
    Hdmi,
    /// USB MJPEG capture exposed as a generic V4L device.
    V4lMjpeg,
    /// USB MJPEG capture on a fixed device node (rk3588 `/dev/usb_capture`).
    UsbMjpeg,
    /// UVC H.264 hardware-compressed camera (`libuvch264src`).
    LibuvcH264,
    /// UVC H.265 hardware-compressed camera (same dual-codec `libuvch264src`).
    UvcH265,
    /// RTMP ingest from a localhost publisher (`rtmpsrc ! flvdemux`).
    RtmpLocalhost,
    /// SRT-on-loopback re-ingest the cloud edge feeds back (`udpsrc ! decodebin`).
    SrtPort4000,
    /// `videotestsrc` colour-bars test program.
    TestPattern,
    /// Blackmagic DeckLink SDI (`decklinkvideosrc`).
    Decklink,
    /// Audio-only program (no video leg).
    AudioOnly,
}

impl SourceKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Camlink => "camlink",
            SourceKind::Hdmi => "hdmi",
            SourceKind::V4lMjpeg => "v4l_mjpeg",
            SourceKind::UsbMjpeg => "usb_mjpeg",
            SourceKind::LibuvcH264 => "libuvc_h264",
            SourceKind::UvcH265 => "libuvc_h265",
            SourceKind::RtmpLocalhost => "rtmp_localhost",
            SourceKind::SrtPort4000 => "srt_port_4000",
            SourceKind::TestPattern => "test_pattern",
            SourceKind::Decklink => "decklink",
            SourceKind::AudioOnly => "audio_only",
        }
    }
}

/// Output video codec / encoder family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// Software `x264enc` (`name=venc_kbps`).
    X264,
    /// Platform hardware H.265 encoder (`name=venc_bps`/`venc_kbps`).
    H265,
}

/// Output audio codec. v1 ships AAC (the only codec the golden corpus exercises);
/// Opus is selectable for realization on hosts without an AAC encoder. See
/// `docs/CRATES.md` "Audio codec support (v1)".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    Aac,
    Opus,
}

/// Resolution preset. Dimensions follow the **corpus** (480p is 852×480, the
/// value ceracoder's pipelines use — not the TS builder's 854).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Resolution {
    P480,
    P720,
    P1080,
    P1440,
    P2160,
}

impl Resolution {
    #[must_use]
    pub fn dims(self) -> (u32, u32) {
        match self {
            Resolution::P480 => (852, 480),
            Resolution::P720 => (1280, 720),
            Resolution::P1080 => (1920, 1080),
            Resolution::P1440 => (2560, 1440),
            Resolution::P2160 => (3840, 2160),
        }
    }
}

/// Frame rate. Carries the exact GStreamer fraction the corpus uses (29.97 is
/// `7013/234`, not `30000/1001`). `F5994` (59.94 fps) is additive (0.4.0): the
/// golden corpus defines no 59.94 fixture, so it adopts the standard broadcast
/// fraction `60000/1001` (the corpus's legacy 29.97 → `7013/234` mapping is
/// deliberately NOT mirrored for 59.94 — no fixture pins it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Framerate {
    F25,
    F2997,
    F30,
    F50,
    F5994,
    F60,
}

impl Framerate {
    /// The `framerate=N/D` fraction string as it appears in caps.
    #[must_use]
    pub fn fraction(self) -> &'static str {
        match self {
            Framerate::F25 => "25/1",
            Framerate::F2997 => "7013/234",
            Framerate::F30 => "30/1",
            Framerate::F50 => "50/1",
            Framerate::F5994 => "60000/1001",
            Framerate::F60 => "60/1",
        }
    }

    /// Integer fps used for GOP math (29.97 rounds to 30, 59.94 rounds to 60).
    #[must_use]
    pub fn fps_int(self) -> u32 {
        match self {
            Framerate::F25 => 25,
            Framerate::F2997 | Framerate::F30 => 30,
            Framerate::F50 => 50,
            Framerate::F5994 | Framerate::F60 => 60,
        }
    }
}

/// Output-encoding knobs (the parts of the request that drive encoder choice and
/// audio).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EncodeSpec {
    pub video: VideoCodec,
    pub audio: AudioCodec,
}

impl EncodeSpec {
    #[must_use]
    pub fn new(video: VideoCodec, audio: AudioCodec) -> Self {
        Self { video, audio }
    }
}

/// Per-build overrides. `None` means "use the source/platform default".
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Overrides {
    pub resolution: Option<Resolution>,
    pub framerate: Option<Framerate>,
    pub audio_device: Option<String>,
    pub video_device: Option<String>,
    /// `x264enc speed-preset` value (software encoder only).
    pub x264_speed_preset: Option<u32>,
    pub bitrate_overlay: Option<bool>,
}

/// One element (or capsfilter) in the graph: a factory, an optional GStreamer
/// name, an optional semantic [`Role`], and ordered string properties (the same
/// string form `gst_parse` would accept).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementSpec {
    pub factory: String,
    pub name: Option<String>,
    pub role: Option<Role>,
    pub props: Vec<(String, String)>,
}

impl ElementSpec {
    #[must_use]
    pub fn new(factory: &str) -> Self {
        Self {
            factory: factory.to_string(),
            name: None,
            role: None,
            props: Vec::new(),
        }
    }

    /// A capsfilter carrying `caps` (e.g. `video/x-raw,width=1920,...`).
    #[must_use]
    pub fn caps(caps: &str) -> Self {
        let mut e = Self::new("capsfilter");
        e.props.push(("caps".to_string(), caps.to_string()));
        e
    }

    #[must_use]
    pub fn named(mut self, name: &str, role: Role) -> Self {
        self.name = Some(name.to_string());
        self.role = Some(role);
        self
    }

    #[must_use]
    pub fn with_role(mut self, role: Role) -> Self {
        self.role = Some(role);
        self
    }

    #[must_use]
    pub fn prop(mut self, key: &str, value: impl Into<String>) -> Self {
        self.props.push((key.to_string(), value.into()));
        self
    }

    #[must_use]
    pub fn prop_value(&self, key: &str) -> Option<&str> {
        self.props
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Semantic role for the named-element registry. Replaces the magic-string
/// element names (`venc_bps`, `overlay`, `appsink`, ...) ceracoder keyed off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    VideoSource,
    AudioSource,
    /// `flvdemux`/`tsdemux` (RTMP/MPEG-TS de-multiplexer).
    Demux,
    /// `decodebin` auto-decoder (SRT/UDP re-ingest).
    Decode,
    PtsFixup,
    VideoDelay,
    AudioDelay,
    Overlay,
    /// Video encoder with a runtime-settable `bitrate` property.
    Encoder,
    AudioEncoder,
    Mux,
    /// `appsink name=appsink` — the program output the transport drains.
    ProgramSink,
}

impl Role {
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Role::VideoSource => "video_source",
            Role::AudioSource => "audio_source",
            Role::Demux => "demux",
            Role::Decode => "decode",
            Role::PtsFixup => "ptsfixup",
            Role::VideoDelay => "v_delay",
            Role::AudioDelay => "a_delay",
            Role::Overlay => "overlay",
            Role::Encoder => "encoder",
            Role::AudioEncoder => "audio_encoder",
            Role::Mux => "mux",
            Role::ProgramSink => "program_sink",
        }
    }
}

/// A directed link between two elements (by index), optionally naming the source
/// pad (`demux.video`, `decode.`) or sink pad. `None` pads are static/auto pads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub from: usize,
    pub from_pad: Option<String>,
    pub to: usize,
    pub to_pad: Option<String>,
}

/// A complete, realizable graph: ordered elements plus explicit links.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphSpec {
    pub elements: Vec<ElementSpec>,
    pub links: Vec<Link>,
}

impl GraphSpec {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an element, returning its index.
    pub fn push(&mut self, element: ElementSpec) -> usize {
        self.elements.push(element);
        self.elements.len() - 1
    }

    pub fn link(&mut self, from: usize, to: usize) {
        self.links.push(Link {
            from,
            from_pad: None,
            to,
            to_pad: None,
        });
    }

    pub fn link_pad(
        &mut self,
        from: usize,
        from_pad: Option<&str>,
        to: usize,
        to_pad: Option<&str>,
    ) {
        self.links.push(Link {
            from,
            from_pad: from_pad.map(str::to_string),
            to,
            to_pad: to_pad.map(str::to_string),
        });
    }

    /// The index of the element carrying `role`, if present.
    #[must_use]
    pub fn role_index(&self, role: Role) -> Option<usize> {
        self.elements.iter().position(|e| e.role == Some(role))
    }

    /// Distinct element factories used, sorted — a quick corpus inventory aid.
    #[must_use]
    pub fn factories(&self) -> BTreeMap<String, usize> {
        let mut m = BTreeMap::new();
        for e in &self.elements {
            *m.entry(e.factory.clone()).or_insert(0) += 1;
        }
        m
    }
}
