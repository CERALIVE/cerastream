//! Characterization snapshots of the graph builder's generated launch strings
//! across the FULL platform × source × audio-mode matrix (device-quality wave 2,
//! todo 5b). This is a GREEN-FIRST characterization test: it pins the CURRENT
//! byte-exact builder output for every enumerated cell so the Wave-E builder split
//! (todo 10) and the probe-driven device-selection change (todo 11) can prove a
//! zero-behavior refactor — the leakage sites those todos move (`/dev/hdmirx`,
//! `/dev/usb_capture`, `hw:CARD=rockchiphdmiin`, `hw:CARD=usbaudio`) are exactly
//! the strings the `hdmirx` / `usb_capture` cells snapshot.
//!
//! ## Matrix
//!
//! The matrix is enumerated EXPLICITLY in `MATRIX` below — 4 platforms × 4 sources
//! × 4 audio modes = 64 cells — and the fixture count is ASSERTED against that
//! product (`4 * 4 * 4`), never hand-counted. Every cell yields one committed
//! fixture file under `tests/fixtures/pipeline-matrix/`:
//!
//! * a `PRESENT` cell snapshots the builder's real launch string, or
//! * an `UNSUPPORTED` cell snapshots an explicit `UNSUPPORTED: <reason>` marker.
//!
//! No cell is skipped silently — a combination the builder does not realize is
//! recorded with the reason it does not exist.
//!
//! ### Why the audio axis is source-derived
//!
//! `graph::build` does NOT take an audio-mode parameter — the audio leg is fixed
//! by the (platform, source) template. So each buildable (platform, source) maps
//! to exactly ONE real audio mode; the other three audio-mode cells for that
//! (platform, source) are marked `UNSUPPORTED` with that fact. This is a faithful
//! characterization of the current coupling (todo 11 will decouple device
//! selection behind the HAL probe seam; these fixtures pin what it must preserve).
//!
//! Fixtures are COMPARED, not regenerated per run: a one-character template change
//! makes the matching snapshot mismatch and the test FAILS with a line diff.
//! Regenerate deliberately with `UPDATE_FIXTURES=1 cargo test -p cerastream-core`.

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use cerastream_core::graph::{
    self, AudioCodec, EncodeSpec, Framerate, GraphSpec, Link, Overrides, PlatformProfile,
    Resolution, SourceKind, VideoCodec,
};
use cerastream_core::sources::spec::{InputKind, SourceSpec};

// --- matrix axes ------------------------------------------------------------

/// The four platforms of the enumerated matrix.
const PLATFORMS: [PlatformProfile; 4] = [
    PlatformProfile::Rk3588,
    PlatformProfile::Jetson,
    PlatformProfile::N100,
    PlatformProfile::Generic,
];

/// The four sources of the enumerated matrix. `UvcH264Passthrough` is the
/// same-codec passthrough path (`build_passthrough`), distinct from a transcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixSource {
    /// `/dev/hdmirx` raw HDMI capture (`SourceKind::Hdmi`).
    Hdmirx,
    /// `/dev/usb_capture` USB MJPEG capture (`SourceKind::UsbMjpeg`).
    UsbCapture,
    /// UVC-H.264 same-codec passthrough (`build_passthrough`, no decode/encode).
    UvcH264Passthrough,
    /// `videotestsrc` colour-bars program (`SourceKind::TestPattern`).
    Test,
}

impl MatrixSource {
    const ALL: [Self; 4] = [
        Self::Hdmirx,
        Self::UsbCapture,
        Self::UvcH264Passthrough,
        Self::Test,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Hdmirx => "hdmirx",
            Self::UsbCapture => "usb_capture",
            Self::UvcH264Passthrough => "uvc_h264_passthrough",
            Self::Test => "test",
        }
    }
}

/// The four audio modes of the enumerated matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioMode {
    /// An `alsasrc` on a named/`hw:` device (hdmi/usb capture ALSA legs).
    AlsaNamed,
    /// Audio demultiplexed from a container source (rtmp/srt embedded).
    Embedded,
    /// A generated silent/test tone (`audiotestsrc` / test-pattern audio).
    Silence,
    /// No audio leg at all (passthrough programs).
    None,
}

impl AudioMode {
    const ALL: [Self; 4] = [Self::AlsaNamed, Self::Embedded, Self::Silence, Self::None];

    fn id(self) -> &'static str {
        match self {
            Self::AlsaNamed => "alsa_named",
            Self::Embedded => "embedded",
            Self::Silence => "silence",
            Self::None => "none",
        }
    }
}

// --- rendering --------------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pipeline-matrix")
}

/// Deterministic, unambiguous textual snapshot of a [`GraphSpec`]. gst-launch flat
/// text cannot express arbitrary branching (demux/decode) without ambiguity, so
/// this dumps every element (factory, name, role, ordered props) and every link
/// (with pads) — a faithful "launch string" that preserves every real string and
/// bites on any template change. No normalization that hides values.
fn render_graph(g: &GraphSpec) -> String {
    let mut out = String::new();
    out.push_str("# elements (index: factory [name=…] [role=…] props…)\n");
    for (i, e) in g.elements.iter().enumerate() {
        let _ = write!(out, "#{i} {}", e.factory);
        if let Some(name) = &e.name {
            let _ = write!(out, " name={name}");
        }
        if let Some(role) = e.role {
            let _ = write!(out, " role={}", role.id());
        }
        for (k, v) in &e.props {
            let _ = write!(out, " {k}={v}");
        }
        out.push('\n');
    }
    out.push_str("# links (from[:pad] -> to[:pad])\n");
    for Link {
        from,
        from_pad,
        to,
        to_pad,
    } in &g.links
    {
        let fp = from_pad
            .as_deref()
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        let tp = to_pad
            .as_deref()
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        let _ = writeln!(out, "{from}{fp} -> {to}{tp}");
    }
    out
}

/// The default UVC-H.264 source spec used for the passthrough cells — a bare,
/// index-0 dual-codec source (matches the engine's passthrough eligibility path).
fn uvc_h264_source() -> SourceSpec {
    SourceSpec::build(InputKind::UvcH264 {
        index: Some(0),
        resolution: Some(Resolution::P1080),
        framerate: Some(Framerate::F30),
        profile_high: false,
    })
}

/// Attempt to build the launch string for a (platform, source). Returns the real
/// audio mode the produced graph carries alongside the rendered string, or an
/// `Err(reason)` when the builder does not realize this combination.
fn build_cell(
    platform: PlatformProfile,
    source: MatrixSource,
) -> Result<(AudioMode, String), String> {
    match source {
        MatrixSource::Hdmirx => {
            let g = graph::build(
                platform,
                SourceKind::Hdmi,
                EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
                &Overrides::default(),
            )
            .map_err(|e| format!("builder rejects {}+hdmi: {e}", platform.as_str()))?;
            Ok((AudioMode::AlsaNamed, render_graph(&g)))
        }
        MatrixSource::UsbCapture => {
            let g = graph::build(
                platform,
                SourceKind::UsbMjpeg,
                EncodeSpec::new(VideoCodec::H265, AudioCodec::Aac),
                &Overrides::default(),
            )
            .map_err(|e| format!("builder rejects {}+usb_mjpeg: {e}", platform.as_str()))?;
            Ok((AudioMode::AlsaNamed, render_graph(&g)))
        }
        MatrixSource::UvcH264Passthrough => {
            // Passthrough is platform-independent: `source -> h264parse -> queue ->
            // mux -> appsink`, no decoder, no encoder, NO audio leg. The graph is
            // identical on every platform (a fact these fixtures pin: if a future
            // refactor makes passthrough platform-dependent, the per-platform
            // fixtures diverge and this test fails).
            let g = graph::build_passthrough(&uvc_h264_source())
                .expect("uvc-h264 passthrough graph builds");
            Ok((AudioMode::None, render_graph(&g)))
        }
        MatrixSource::Test => {
            let video = if platform == PlatformProfile::Generic {
                VideoCodec::X264
            } else {
                VideoCodec::H265
            };
            let g = graph::build(
                platform,
                SourceKind::TestPattern,
                EncodeSpec::new(video, AudioCodec::Aac),
                &Overrides::default(),
            )
            .map_err(|e| format!("builder rejects {}+test_pattern: {e}", platform.as_str()))?;
            Ok((AudioMode::Silence, render_graph(&g)))
        }
    }
}

/// Render one matrix cell to its fixture body: the launch string when the cell is
/// PRESENT (this platform/source builds AND its audio leg matches `audio`), else
/// an explicit `UNSUPPORTED: <reason>` marker.
fn render_cell(platform: PlatformProfile, source: MatrixSource, audio: AudioMode) -> String {
    let header = format!(
        "# cell: platform={} source={} audio={}\n",
        platform.as_str(),
        source.id(),
        audio.id()
    );
    match build_cell(platform, source) {
        Ok((real_audio, launch)) => {
            if real_audio == audio {
                format!("{header}# status: PRESENT\n{launch}")
            } else {
                format!(
                    "{header}# status: UNSUPPORTED\n# reason: {}+{} produces audio mode '{}', not '{}' (audio is source-derived; see module docs)\n",
                    platform.as_str(),
                    source.id(),
                    real_audio.id(),
                    audio.id(),
                )
            }
        }
        Err(reason) => format!("{header}# status: UNSUPPORTED\n# reason: {reason}\n"),
    }
}

/// The full enumerated matrix, computed as the cartesian product of the three
/// axes — 4 × 4 × 4. Order is stable (platform-major, then source, then audio).
fn matrix() -> Vec<(PlatformProfile, MatrixSource, AudioMode)> {
    let mut cells = Vec::new();
    for platform in PLATFORMS {
        for source in MatrixSource::ALL {
            for audio in AudioMode::ALL {
                cells.push((platform, source, audio));
            }
        }
    }
    cells
}

fn cell_name(platform: PlatformProfile, source: MatrixSource, audio: AudioMode) -> String {
    format!("{}__{}__{}", platform.as_str(), source.id(), audio.id())
}

fn assert_snapshot(name: &str, actual: &str) {
    let path = fixtures_dir().join(format!("{name}.pipeline"));
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!("missing fixture {name}.pipeline — run with UPDATE_FIXTURES=1 to generate")
    });
    if actual != expected {
        panic!(
            "pipeline-matrix snapshot mismatch for {name}.pipeline:\n{}",
            first_diff(&expected, actual)
        );
    }
}

fn first_diff(expected: &str, actual: &str) -> String {
    for (i, (e, a)) in expected.lines().zip(actual.lines()).enumerate() {
        if e != a {
            return format!("  line {}:\n  - expected: {e}\n  + actual:   {a}", i + 1);
        }
    }
    format!(
        "  line count differs: expected {} lines, actual {} lines",
        expected.lines().count(),
        actual.lines().count()
    )
}

// --- the tests --------------------------------------------------------------

#[test]
fn pipeline_matrix_snapshots_match_committed_fixtures() {
    for (platform, source, audio) in matrix() {
        let body = render_cell(platform, source, audio);
        assert_snapshot(&cell_name(platform, source, audio), &body);
    }
}

/// The enumerated matrix size is the product of the three axes; the on-disk
/// fixture count MUST equal it (every cell present or explicitly unsupported —
/// none skipped). The count is COMPUTED from the axes, never hand-typed.
#[test]
fn pipeline_matrix_fixture_count_matches_enumerated_matrix() {
    let expected = PLATFORMS.len() * MatrixSource::ALL.len() * AudioMode::ALL.len();
    assert_eq!(expected, 4 * 4 * 4, "matrix axes drifted from 4 × 4 × 4");

    let cells = matrix();
    assert_eq!(
        cells.len(),
        expected,
        "enumerated cell count != axis product"
    );

    // Every enumerated cell has a committed fixture file.
    let dir = fixtures_dir();
    let mut on_disk = 0usize;
    for entry in fs::read_dir(&dir).expect("read matrix fixtures dir") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) == Some("pipeline") {
            on_disk += 1;
        }
    }
    assert_eq!(
        on_disk, expected,
        "fixture file count ({on_disk}) != enumerated matrix size ({expected})"
    );

    // And each enumerated cell name maps to an existing file (no orphans/gaps).
    for (platform, source, audio) in cells {
        let path = dir.join(format!("{}.pipeline", cell_name(platform, source, audio)));
        assert!(path.exists(), "missing fixture for cell {}", path.display());
    }
}

/// Sanity: the matrix has a non-trivial number of PRESENT cells and marks the
/// rest UNSUPPORTED — proving the snapshots carry real launch strings, not all
/// markers. Also pins the exact present/unsupported split so a refactor that
/// silently drops a source on a platform is caught.
#[test]
fn pipeline_matrix_present_and_unsupported_split_is_pinned() {
    let mut present = 0usize;
    let mut unsupported = 0usize;
    for (platform, source, audio) in matrix() {
        let body = render_cell(platform, source, audio);
        if body.contains("# status: PRESENT") {
            present += 1;
        } else if body.contains("# status: UNSUPPORTED") {
            unsupported += 1;
        } else {
            panic!(
                "cell {}/{}/{} has no status marker",
                platform.as_str(),
                source.id(),
                audio.id()
            );
        }
    }
    // Present cells (one real audio mode per buildable platform/source):
    //   rk3588: hdmirx(alsa_named), usb_capture(alsa_named), passthrough(none), test(silence) = 4
    //   jetson: passthrough(none), test(silence) = 2
    //   n100:   passthrough(none), test(silence) = 2
    //   generic: passthrough(none), test(silence) = 2
    // = 10 present, 54 unsupported.
    assert_eq!(
        present, 10,
        "PRESENT cell count drifted (a source appeared/vanished on a platform)"
    );
    assert_eq!(unsupported, 54, "UNSUPPORTED cell count drifted");
    assert_eq!(present + unsupported, 64);
}
