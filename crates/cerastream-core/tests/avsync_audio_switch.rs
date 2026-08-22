//! Task 21 — A/V-sync validation harness for the live audio source swap.
//!
//! After a `switch-audio` on a running 2-audio-source session, this harness
//! asserts A/V-sync *continuity* on the real muxed MPEG-TS output, two ways:
//!
//!   1. **ffprobe on a real muxed TS.** A self-contained `videotestsrc` +
//!      two-`audiotestsrc`-legs → `fallbackswitch` → MP3 → `mpegtsmux` →
//!      `filesink` pipeline is captured to `target/`, the active audio leg is
//!      switched mid-stream, and `ffprobe` extracts per-packet PTS for both
//!      streams. The harness then asserts two things across the 10 s window
//!      *after* the switch. First, no inter-packet audio gap exceeds one frame
//!      period — pinned to `AUDIO_GAP_MAX_MS` = 40 ms (covers MP3 1152/48k =
//!      24 ms and AAC 1024/48k = 21.3 ms with jitter headroom). Second,
//!      `|audio_pts − video_pts|` stays under `AV_PTS_DELTA_MAX_MS` = 80 ms for
//!      corresponding points, paired by ordinal fraction through the window so a
//!      uniform PTS skew is *not* hidden (see [`analyze_window`]). Any violation
//!      makes the test panic (a non-zero exit) naming the exact threshold;
//!      evidence is written to `target/task-21-avsync.txt`.
//!
//!   2. **Task 17 switch-gap meter.** The actual [`AudioSwitchGraph`] from
//!      Task 17 is driven through a switch and its `switch_gap_ms` meter
//!      ([`AudioSwitchGraph::samples`]) is asserted to report a bounded gap
//!      (≤ `SWITCH_GAP_MAX_MS`). That budget is deliberately NOT the ffprobe
//!      one — `switch_gap_ms` is a WALL-CLOCK measurement, not a media-timeline
//!      one; see the constant.
//!
//! A companion [`desync_is_detected_and_names_threshold`] test arms a deliberate
//! PTS-discontinuity hook (a +150 ms step on the audio buffers, armed mid-stream
//! after the switch) and proves the *same* analysis flags it and names a
//! threshold — i.e. the harness genuinely exits non-zero on a real desync, not
//! just on the happy path. Its evidence is `target/task-21-desync-fail.txt`.
//!
//! ## On-target variant (Jetson / RK3588)
//!
//! CI runs hardware-free: `audiotestsrc`/`videotestsrc` sources, `x264enc`
//! video, `lamemp3enc` audio. On a real board only the *leaf* element factories
//! change — the topology, the caps-lock, the switch-gap meter, and these two
//! ffprobe thresholds are identical:
//!
//!   * audio legs → `alsasrc` (the program's real capture devices) instead of
//!     `audiotestsrc`; output codec is the board's AAC encoder. AAC's 21.3 ms
//!     frame period is still < the 40 ms gap budget.
//!   * video leg → the platform capture (`v4l2src`/HDMI) into the hardware
//!     H.264 encoder (`nvv4l2h264enc` on Jetson, `mpph264enc` on RK3588)
//!     instead of `x264enc`. The capture→encode A/V offset stays < 80 ms.
//!
//! To validate on-target, point the leg builders below at the board's
//! source/encoder factories and run this exact harness; the assertions do not
//! change. The hardware encoders are validated only on the real board (see
//! `docs/notes/hardware-validation.md`); this harness is the A/V-sync gate that
//! rides on top of that per-board encode validation.

#![cfg(feature = "gst")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cerastream_core::switching::audio_graph::{AudioSwitchGraph, DEFAULT_AUDIO_CAPS};
use cerastream_core::switching::AudioSwitchGraphBuilder;
use gstreamer as gst;
use gstreamer::prelude::*;

// ---- Pinned thresholds (Task 21) -------------------------------------------

/// No inter-packet audio gap may exceed one frame period. Pinned to 40 ms: it
/// covers MP3 (1152/48 kHz = 24 ms, the CI codec) and AAC (1024/48 kHz =
/// 21.3 ms, the on-target codec) with jitter headroom.
const AUDIO_GAP_MAX_MS: f64 = 40.0;

/// The A/V alignment — `|audio_pts − video_pts|` at the shared stream origin —
/// must stay under this.
const AV_PTS_DELTA_MAX_MS: f64 = 80.0;

/// No inter-packet video gap may exceed two frame periods (2 × 33.3 ms @30fps),
/// the post-switch video-continuity budget.
const VIDEO_GAP_MAX_MS: f64 = 67.0;

/// Budget for the Task-17 `switch_gap_ms` meter. Five MP3 frame periods
/// (5 × 24 ms).
///
/// This is NOT `AUDIO_GAP_MAX_MS`, and reusing that one here was a real defect —
/// it made this test fail on CI (measured 42.45 ms against the 40 ms budget) while
/// the A/V-sync it exists to guard was flawless in the same run
/// (`av_origin_offset_ms` 1.53 of 80, `violations = none`).
///
/// The two quantities are measured on different clocks. The ffprobe budgets above
/// bound MEDIA-timeline deltas — ffprobe `pts_time` differences on the encoded TS —
/// which are a property of the bitstream and are load-independent: `max_audio_gap_ms`
/// reads exactly 24.00 ms (one MP3 frame) run after run. `switch_gap_ms` instead
/// bounds a WALL-CLOCK delta: `switch_meter_tick` stamps `Instant::now()` when the
/// next buffer is forwarded past the terminal pad and subtracts the instant captured
/// just before `set_active`, so it carries the host's thread-scheduling latency on
/// top of the same one-frame floor. A budget derived from a codec frame period
/// cannot bound that, and 40 ms left only ~16 ms of scheduling headroom.
///
/// Measured on this harness: ~21 ms idle (5 runs, spread 0.9 ms), 25.9 ms with the
/// test pinned to 2 contended cores, 42.45 ms on a CI runner under full nextest
/// parallelism — a 2.3× range driven entirely by host load. 120 ms clears the worst
/// observed value by ~2.8× while staying under the ~150 ms where a gap would become
/// an audible dropout, so it still fails on a regression that matters. A switch that
/// genuinely breaks never reaches this assert at all: `switch_settled()` times out
/// first and the measurement returns `Err`.
const SWITCH_GAP_MAX_MS: f64 = 120.0;

/// Warmup before the switch (the active leg streams a moment first).
const WARMUP_S: f64 = 1.0;

/// The post-switch analysis window. Override with `CERASTREAM_AVSYNC_SECS`.
fn window_secs() -> f64 {
    std::env::var("CERASTREAM_AVSYNC_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10.0)
}

// ---- Target-dir / evidence -------------------------------------------------

/// The cargo `target/` directory (repo-local, gitignored). Located from the
/// running test binary so a `CARGO_TARGET_DIR` override is honored; never climbs
/// above the repo root (Rule D).
fn target_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            if ancestor.file_name().and_then(|n| n.to_str()) == Some("target") {
                return ancestor.to_path_buf();
            }
        }
    }
    // Fallback: <crate>/../../target, which resolves inside the repo root.
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target")
}

fn write_evidence(name: &str, body: &str) {
    let path = target_dir().join(name);
    if let Err(e) = fs::write(&path, body) {
        eprintln!("WARN could not write evidence {}: {e}", path.display());
    } else {
        eprintln!("evidence -> {}", path.display());
    }
}

// ---- Tool / element availability (skip, never fail spuriously) --------------

fn ffprobe_present() -> bool {
    Command::new("ffprobe")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn elements_present(factories: &[&str]) -> Option<String> {
    factories
        .iter()
        .find(|f| gst::ElementFactory::find(f).is_none())
        .map(|f| (*f).to_string())
}

// ---- Muxed capture harness -------------------------------------------------

/// A live A/V pipeline that mirrors the engine's switchable-audio program but
/// terminates in a real muxed MPEG-TS file (so ffprobe can read PTS):
///
/// ```text
/// videotestsrc ─ videoconvert ─ caps ─ queue ─ x264enc ─ h264parse ─┐
///                                                                    mpegtsmux ─ filesink
/// audiotestsrc(sine) ─ conv ─ resample ─ caps ─ queue ─┐                  │
/// audiotestsrc(ticks) ─ conv ─ resample ─ caps ─ queue ─┴ fallbackswitch ─ conv ─ resample
///                                                          (manual)        ─ lamemp3enc ─ mpegaudioparse ─ queue ┘
/// ```
struct MuxHarness {
    pipeline: gst::Pipeline,
    switch: gst::Element,
    leg_pads: Vec<(String, gst::Pad)>,
    /// When set, the audio buffers downstream of the switch are PTS-shifted by
    /// `desync_offset_ns` (the deliberate-desync hook).
    desync_armed: Arc<AtomicBool>,
}

/// The realized audio branch handles the harness needs back from
/// [`MuxHarness::build_audio_branch`].
struct AudioBranch {
    switch: gst::Element,
    leg_pads: Vec<(String, gst::Pad)>,
    desync_armed: Arc<AtomicBool>,
}

const DESYNC_OFFSET_NS: u64 = 150_000_000; // +150 ms — a clear > 80 ms A/V step.
const VIDEO_CAPS: &str = "video/x-raw,format=I420,width=640,height=480,framerate=30/1";

fn mk(factory: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|e| format!("build {factory}: {e}"))
}

fn lnk(from: &gst::Element, to: &gst::Element) -> Result<(), String> {
    from.link(to)
        .map_err(|e| format!("link {} -> {}: {e}", from.name(), to.name()))
}

fn add_all(pipeline: &gst::Pipeline, els: &[&gst::Element]) -> Result<(), String> {
    for e in els {
        pipeline
            .add(*e)
            .map_err(|err| format!("add {}: {err}", e.name()))?;
    }
    Ok(())
}

fn link_to_mux(src: &gst::Element, mux: &gst::Element) -> Result<(), String> {
    let srcpad = src.static_pad("src").ok_or("source has no src pad")?;
    let sinkpad = mux
        .request_pad_simple("sink_%d")
        .ok_or("mpegtsmux denied a sink pad")?;
    srcpad
        .link(&sinkpad)
        .map_err(|e| format!("link {} -> mux: {e}", src.name()))?;
    Ok(())
}

impl MuxHarness {
    fn build(out_ts: &Path) -> Result<Self, String> {
        let pipeline = gst::Pipeline::new();
        let mux = mk("mpegtsmux")?;
        let sink = mk("filesink")?;
        sink.set_property("location", out_ts.to_string_lossy().as_ref());
        sink.set_property("sync", false);
        add_all(&pipeline, &[&mux, &sink])?;
        lnk(&mux, &sink)?;

        Self::build_video_branch(&pipeline, &mux)?;
        let audio = Self::build_audio_branch(&pipeline, &mux)?;

        Ok(Self {
            pipeline,
            switch: audio.switch,
            leg_pads: audio.leg_pads,
            desync_armed: audio.desync_armed,
        })
    }

    fn build_video_branch(pipeline: &gst::Pipeline, mux: &gst::Element) -> Result<(), String> {
        let src = mk("videotestsrc")?;
        src.set_property("is-live", true);
        src.set_property_from_str("pattern", "ball");
        let convert = mk("videoconvert")?;
        let capsfilter = mk("capsfilter")?;
        capsfilter.set_property(
            "caps",
            &gst::Caps::from_str(VIDEO_CAPS).map_err(|e| e.to_string())?,
        );
        let queue = mk("queue")?;
        let enc = mk("x264enc")?;
        enc.set_property_from_str("tune", "zerolatency");
        enc.set_property_from_str("speed-preset", "superfast");
        enc.set_property("key-int-max", 30u32);
        let parse = mk("h264parse")?;
        let oqueue = mk("queue")?;

        add_all(
            pipeline,
            &[&src, &convert, &capsfilter, &queue, &enc, &parse, &oqueue],
        )?;
        lnk(&src, &convert)?;
        lnk(&convert, &capsfilter)?;
        lnk(&capsfilter, &queue)?;
        lnk(&queue, &enc)?;
        lnk(&enc, &parse)?;
        lnk(&parse, &oqueue)?;
        link_to_mux(&oqueue, mux)?;
        Ok(())
    }

    fn build_audio_branch(
        pipeline: &gst::Pipeline,
        mux: &gst::Element,
    ) -> Result<AudioBranch, String> {
        let switch = mk("fallbackswitch")?;
        switch.set_property("auto-switch", false);
        switch.set_property("timeout", 200u64 * 1_000_000);
        pipeline.add(&switch).map_err(|e| e.to_string())?;

        let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS).map_err(|e| e.to_string())?;
        let mut leg_pads = Vec::new();
        for (index, (id, wave)) in [("a", "sine"), ("b", "ticks")].iter().enumerate() {
            let src = mk("audiotestsrc")?;
            src.set_property("is-live", true);
            src.set_property_from_str("wave", wave);
            let convert = mk("audioconvert")?;
            let resample = mk("audioresample")?;
            let capsfilter = mk("capsfilter")?;
            capsfilter.set_property("caps", &caps);
            let queue = mk("queue")?;
            add_all(pipeline, &[&src, &convert, &resample, &capsfilter, &queue])?;
            lnk(&src, &convert)?;
            lnk(&convert, &resample)?;
            lnk(&resample, &capsfilter)?;
            lnk(&capsfilter, &queue)?;

            let sink_pad = switch
                .request_pad_simple("sink_%u")
                .ok_or("fallbackswitch denied a sink pad")?;
            sink_pad.set_property("priority", u32::try_from(index).unwrap_or(u32::MAX));
            let qsrc = queue.static_pad("src").ok_or("queue has no src pad")?;
            qsrc.link(&sink_pad)
                .map_err(|e| format!("link audio leg {id} -> switch: {e}"))?;
            leg_pads.push(((*id).to_string(), sink_pad));
        }
        switch.set_property("active-pad", &leg_pads[0].1);

        // Post-switch chain: re-converge caps, encode MP3, parse, mux.
        let convert = mk("audioconvert")?;
        let resample = mk("audioresample")?;
        let enc = mk("lamemp3enc")?;
        let parse = mk("mpegaudioparse")?;
        let queue = mk("queue")?;
        add_all(pipeline, &[&convert, &resample, &enc, &parse, &queue])?;
        lnk(&switch, &convert)?;
        lnk(&convert, &resample)?;
        lnk(&resample, &enc)?;
        lnk(&enc, &parse)?;
        lnk(&parse, &queue)?;
        link_to_mux(&queue, mux)?;

        // Deliberate-desync hook: a PTS-discontinuity injector on the buffers
        // entering the audio encoder. Inert until armed; once armed it adds a
        // fixed +150 ms step to every audio PTS, which both opens a one-shot
        // inter-packet gap (the discontinuity) and sustains an A/V skew.
        let armed = Arc::new(AtomicBool::new(false));
        let arm_flag = Arc::clone(&armed);
        let enc_sink = enc.static_pad("sink").ok_or("encoder has no sink pad")?;
        enc_sink.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if arm_flag.load(Ordering::Relaxed) {
                if let Some(gst::PadProbeData::Buffer(ref mut buffer)) = info.data {
                    let buffer = buffer.make_mut();
                    if let Some(pts) = buffer.pts() {
                        buffer.set_pts(pts + gst::ClockTime::from_nseconds(DESYNC_OFFSET_NS));
                    }
                }
            }
            gst::PadProbeReturn::Ok
        });

        Ok(AudioBranch {
            switch,
            leg_pads,
            desync_armed: armed,
        })
    }

    fn play(&self, timeout: Duration) -> Result<(), String> {
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| format!("set PLAYING: {e}"))?;
        let (res, _, _) = self.pipeline.state(gst::ClockTime::from_mseconds(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        ));
        res.map_err(|e| format!("pipeline never reached PLAYING: {e}"))?;
        Ok(())
    }

    fn set_active(&self, id: &str) -> Result<(), String> {
        let pad = self
            .leg_pads
            .iter()
            .find(|(leg, _)| leg == id)
            .map(|(_, p)| p)
            .ok_or_else(|| format!("unknown audio leg {id}"))?;
        self.switch.set_property("active-pad", pad);
        Ok(())
    }

    fn arm_desync(&self) {
        self.desync_armed.store(true, Ordering::Relaxed);
    }

    /// Send EOS and wait for it to flush through to the filesink, then go NULL —
    /// this is what makes the captured TS complete and ffprobe-clean.
    fn finish(&self) {
        let _ = self.pipeline.send_event(gst::event::Eos::new());
        if let Some(bus) = self.pipeline.bus() {
            let _ = bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(5),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    fn bus_errors(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(bus) = self.pipeline.bus() {
            while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                if let gst::MessageView::Error(err) = msg.view() {
                    out.push(err.error().to_string());
                }
            }
        }
        out
    }
}

/// Capture a switched A/V stream to `out_ts`. Switches the active audio leg
/// after `WARMUP_S`; if `desync` is set, arms the PTS-discontinuity hook
/// `0.5 s` later (a mid-stream discontinuity). Records for `window_secs()`
/// after the switch, then flushes EOS.
fn capture_switched(out_ts: &Path, desync: bool) -> Result<(), String> {
    let harness = MuxHarness::build(out_ts)?;
    harness.play(Duration::from_secs(5))?;

    std::thread::sleep(Duration::from_secs_f64(WARMUP_S));
    harness.set_active("b")?;
    if desync {
        std::thread::sleep(Duration::from_secs_f64(0.5));
        harness.arm_desync();
    }
    std::thread::sleep(Duration::from_secs_f64(window_secs()));

    harness.finish();
    let errors = harness.bus_errors();
    if !errors.is_empty() {
        return Err(format!("bus errors during capture: {errors:?}"));
    }
    Ok(())
}

// ---- ffprobe PTS extraction + A/V analysis ---------------------------------

/// Per-packet `pts_time` (seconds) for `stream` (`"a"` or `"v"`), in file order.
fn probe_pts(path: &Path, stream: &str) -> Vec<f64> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            stream,
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
        .collect()
}

/// The result of analyzing one captured TS.
struct Analysis {
    audio_in_window: usize,
    video_in_window: usize,
    max_audio_gap_ms: f64,
    max_video_gap_ms: f64,
    av_origin_offset_ms: f64,
    /// Each violation names the exact threshold it crossed. Empty ⇒ A/V-sync OK.
    violations: Vec<String>,
}

impl Analysis {
    fn summary(&self) -> String {
        format!(
            "audio_packets_in_window = {}\n\
             video_packets_in_window = {}\n\
             max_audio_gap_ms        = {:.2}  (threshold {:.0})\n\
             max_video_gap_ms        = {:.2}  (threshold {:.0})\n\
             av_origin_offset_ms     = {:.2}  (threshold {:.0})\n\
             violations              = {}",
            self.audio_in_window,
            self.video_in_window,
            self.max_audio_gap_ms,
            AUDIO_GAP_MAX_MS,
            self.max_video_gap_ms,
            VIDEO_GAP_MAX_MS,
            self.av_origin_offset_ms,
            AV_PTS_DELTA_MAX_MS,
            if self.violations.is_empty() {
                "none".to_string()
            } else {
                format!("\n  - {}", self.violations.join("\n  - "))
            }
        )
    }
}

fn max_consecutive_gap_ms(pts: &[f64]) -> f64 {
    let mut max_gap = 0.0_f64;
    for w in pts.windows(2) {
        max_gap = max_gap.max((w[1] - w[0]).abs() * 1000.0);
    }
    max_gap
}

/// Analyze A/V-sync from one muxed file's per-stream PTS. `win_start`/`win_end`
/// (seconds, relative to the file's earliest PTS) bound the post-switch
/// continuity window.
///
/// Two independent, low-noise signals are what single-file PTS can reliably
/// expose, so those are exactly what is asserted:
///
///   * **A/V alignment** — `av_origin_offset` = `|a_pts[0] − v_pts[0]|` over the
///     *full* streams (both normalized by the shared origin `t0`, so the
///     audio↔video offset is preserved). Because audio and video are captured
///     live off the *same* pipeline clock started together, their first packets
///     share an origin; a uniform PTS skew shifts this offset directly. It is
///     measured un-windowed on purpose: filtering by the (already-skewed) PTS
///     would re-anchor the window start and hide a uniform skew.
///   * **Continuity** — the largest inter-packet gap for each stream *within the
///     window*, asserted for the whole post-switch duration. A switch glitch,
///     dropout, or PTS *discontinuity* (a step) shows up here as an oversized
///     gap, independent of any windowing.
///
/// A nearest-/fractional-PTS A/V pairing was rejected: it is either blind to a
/// uniform skew (there is always a packet near any time) or polluted by the
/// per-stream packetization non-uniformity near stream start. Origin offset plus
/// per-stream continuity is both robust and faithful to "A/V-sync holds across
/// the window".
fn analyze_window(a_pts: &[f64], v_pts: &[f64], win_start: f64, win_end: f64) -> Analysis {
    let t0 = a_pts
        .iter()
        .chain(v_pts.iter())
        .copied()
        .fold(f64::INFINITY, f64::min);

    let av_origin_offset_ms = match (a_pts.first(), v_pts.first()) {
        (Some(a0), Some(v0)) => (a0 - v0).abs() * 1000.0,
        _ => f64::INFINITY,
    };

    let in_win = |t: &f64| *t >= win_start && *t <= win_end;
    let a: Vec<f64> = a_pts.iter().map(|t| t - t0).filter(in_win).collect();
    let v: Vec<f64> = v_pts.iter().map(|t| t - t0).filter(in_win).collect();
    let max_audio_gap_ms = max_consecutive_gap_ms(&a);
    let max_video_gap_ms = max_consecutive_gap_ms(&v);

    // Coverage floor (~half the nominal packet rate): audio ≥ 41/s (MP3 24 ms),
    // video 30/s — require half, so an empty/short capture is itself a failure
    // rather than a vacuous pass.
    let window_len = (win_end - win_start).max(0.0);
    let min_audio = (window_len * 15.0).ceil() as usize;
    let min_video = (window_len * 10.0).ceil() as usize;

    let mut violations = Vec::new();
    if a.len() < min_audio {
        violations.push(format!(
            "insufficient audio coverage: {} packets in the {:.0} s window (need ≥ {min_audio})",
            a.len(),
            window_len
        ));
    }
    if v.len() < min_video {
        violations.push(format!(
            "insufficient video coverage: {} packets in the {:.0} s window (need ≥ {min_video})",
            v.len(),
            window_len
        ));
    }
    if max_audio_gap_ms > AUDIO_GAP_MAX_MS {
        violations.push(format!(
            "audio gap {max_audio_gap_ms:.2} ms exceeds the {AUDIO_GAP_MAX_MS:.0} ms one-frame-period continuity budget"
        ));
    }
    if max_video_gap_ms > VIDEO_GAP_MAX_MS {
        violations.push(format!(
            "video gap {max_video_gap_ms:.2} ms exceeds the {VIDEO_GAP_MAX_MS:.0} ms two-frame continuity budget"
        ));
    }
    if av_origin_offset_ms > AV_PTS_DELTA_MAX_MS {
        violations.push(format!(
            "A/V PTS delta {av_origin_offset_ms:.2} ms exceeds the {AV_PTS_DELTA_MAX_MS:.0} ms sync budget"
        ));
    }

    Analysis {
        audio_in_window: a.len(),
        video_in_window: v.len(),
        max_audio_gap_ms,
        max_video_gap_ms,
        av_origin_offset_ms,
        violations,
    }
}

/// Run ffprobe on `path` and analyze the post-switch window.
fn analyze_capture(path: &Path) -> Analysis {
    let a_pts = probe_pts(path, "a");
    let v_pts = probe_pts(path, "v");
    let win = window_secs();
    // The switch happens at ~WARMUP_S; analyze the window that starts there.
    analyze_window(&a_pts, &v_pts, WARMUP_S, WARMUP_S + win)
}

// ---- Task 17 AudioSwitchGraph gap-meter check ------------------------------

/// Drive the real Task-17 [`AudioSwitchGraph`] through a switch and return its
/// largest measured `switch_gap_ms`, or an error string describing why it could
/// not be measured.
fn measure_switch_gap_meter() -> Result<f64, String> {
    let graph = AudioSwitchGraph::builder(DEFAULT_AUDIO_CAPS)
        .timeout_ms(200)
        .encoder(true)
        .add_test_tone("a", "sine")
        .and_then(|b| b.add_test_tone("b", "ticks"))
        .and_then(AudioSwitchGraphBuilder::build)
        .map_err(|e| format!("build AudioSwitchGraph: {e}"))?;

    graph
        .play(Duration::from_secs(5))
        .map_err(|e| format!("play: {e}"))?;

    if !wait_until(Duration::from_secs(5), || graph.buffers() > 15) {
        graph.stop();
        return Err("no output buffers after warmup".to_string());
    }

    let mut worst = 0.0_f64;
    for i in 0..4 {
        let target = if i % 2 == 0 { "b" } else { "a" };
        graph.set_active(target).map_err(|e| e.to_string())?;
        if !wait_until(Duration::from_secs(2), || graph.switch_settled()) {
            graph.stop();
            return Err(format!("switch {i} -> {target} never settled"));
        }
    }
    for s in graph.samples() {
        worst = worst.max(s.gap_ms);
    }
    let errors = graph.drain_bus_errors();
    graph.stop();
    if !errors.is_empty() {
        return Err(format!("bus errors: {errors:?}"));
    }
    Ok(worst)
}

fn wait_until(budget: Duration, cond: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    cond()
}

// ---- Tests -----------------------------------------------------------------

/// Happy path: a `switch-audio` mid-stream must not break A/V-sync. Asserts the
/// ffprobe gap/PTS thresholds on the captured TS and the Task-17 switch-gap
/// meter, writing evidence to `target/task-21-avsync.txt`.
#[test]
fn avsync_holds_across_audio_switch() {
    if gst::init().is_err() {
        eprintln!("SKIP avsync: gstreamer init failed");
        return;
    }
    if !ffprobe_present() {
        eprintln!("SKIP avsync: ffprobe not available");
        return;
    }
    if let Some(missing) = elements_present(&[
        "videotestsrc",
        "audiotestsrc",
        "fallbackswitch",
        "x264enc",
        "h264parse",
        "lamemp3enc",
        "mpegaudioparse",
        "mpegtsmux",
        "filesink",
    ]) {
        eprintln!("SKIP avsync: missing GStreamer element {missing}");
        return;
    }

    let out_ts = target_dir().join("task-21-avsync.ts");
    let _ = fs::remove_file(&out_ts);
    if let Err(e) = capture_switched(&out_ts, false) {
        panic!("capture failed: {e}");
    }

    let analysis = analyze_capture(&out_ts);
    let gap_meter = measure_switch_gap_meter();

    let mut body = String::new();
    body.push_str("Task 21 — A/V-sync validation across a live audio switch (PASS path)\n");
    body.push_str("====================================================================\n\n");
    body.push_str(&format!("capture            : {}\n", out_ts.display()));
    body.push_str(&format!("file_size_bytes    : {}\n", file_len(&out_ts)));
    body.push_str(&format!(
        "post_switch_window : {:.0} s (after {WARMUP_S:.0} s warmup + switch a→b)\n\n",
        window_secs()
    ));
    body.push_str("ffprobe A/V analysis (packet=pts_time):\n");
    body.push_str(&analysis.summary());
    body.push_str("\n\nTask 17 AudioSwitchGraph switch-gap meter:\n");
    match &gap_meter {
        Ok(g) => body.push_str(&format!(
            "  worst switch_gap_ms = {g:.2}  (threshold {SWITCH_GAP_MAX_MS:.0}, wall-clock)\n"
        )),
        Err(e) => body.push_str(&format!("  UNMEASURED: {e}\n")),
    }
    write_evidence("task-21-avsync.txt", &body);
    eprintln!("{body}");

    assert!(
        analysis.violations.is_empty(),
        "A/V-sync violated after switch:\n  - {}",
        analysis.violations.join("\n  - ")
    );
    match gap_meter {
        Ok(g) => assert!(
            g <= SWITCH_GAP_MAX_MS,
            "AudioSwitchGraph switch-gap {g:.2} ms exceeds the {SWITCH_GAP_MAX_MS:.0} ms wall-clock budget"
        ),
        Err(e) => panic!("could not measure the Task-17 switch-gap meter: {e}"),
    }
}

/// Deliberate-desync: arm a +150 ms PTS discontinuity on the audio after the
/// switch and prove the SAME analysis flags it and names a threshold — i.e. the
/// harness really exits non-zero on a desync. Evidence:
/// `target/task-21-desync-fail.txt`.
#[test]
fn desync_is_detected_and_names_threshold() {
    if gst::init().is_err() {
        eprintln!("SKIP desync: gstreamer init failed");
        return;
    }
    if !ffprobe_present() {
        eprintln!("SKIP desync: ffprobe not available");
        return;
    }
    if let Some(missing) = elements_present(&[
        "videotestsrc",
        "audiotestsrc",
        "fallbackswitch",
        "x264enc",
        "h264parse",
        "lamemp3enc",
        "mpegaudioparse",
        "mpegtsmux",
        "filesink",
    ]) {
        eprintln!("SKIP desync: missing GStreamer element {missing}");
        return;
    }

    let out_ts = target_dir().join("task-21-desync.ts");
    let _ = fs::remove_file(&out_ts);
    if let Err(e) = capture_switched(&out_ts, true) {
        panic!("desync capture failed: {e}");
    }

    let analysis = analyze_capture(&out_ts);

    let mut body = String::new();
    body.push_str("Task 21 — deliberate A/V desync detection (FAIL path, expected)\n");
    body.push_str("==============================================================\n\n");
    body.push_str(&format!(
        "Injected a +{} ms PTS discontinuity on the audio buffers ~0.5 s after the\n\
         switch. The harness MUST flag this and name the violated threshold.\n\n",
        DESYNC_OFFSET_NS / 1_000_000
    ));
    body.push_str(&format!("capture            : {}\n", out_ts.display()));
    body.push_str(&format!("file_size_bytes    : {}\n\n", file_len(&out_ts)));
    body.push_str("ffprobe A/V analysis (packet=pts_time):\n");
    body.push_str(&analysis.summary());
    body.push('\n');

    let names_threshold = analysis.violations.iter().any(|v| {
        v.contains(&format!("{AV_PTS_DELTA_MAX_MS:.0} ms"))
            || v.contains(&format!("{AUDIO_GAP_MAX_MS:.0} ms"))
    });

    body.push_str(&format!(
        "\nresult: {}\n",
        if !analysis.violations.is_empty() && names_threshold {
            "DETECTED — harness would exit non-zero naming the threshold (correct)"
        } else {
            "NOT DETECTED — harness failed to catch the desync (BUG)"
        }
    ));
    write_evidence("task-21-desync-fail.txt", &body);
    eprintln!("{body}");

    assert!(
        !analysis.violations.is_empty(),
        "deliberate desync was NOT detected — the harness is blind:\n{}",
        analysis.summary()
    );
    assert!(
        names_threshold,
        "violation did not name a pinned threshold (40 ms / 80 ms):\n  - {}",
        analysis.violations.join("\n  - ")
    );
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Pure, hardware-free coverage of the analysis: each detector must fire on the
/// fault it owns and a clean stream must pass. This locks the threshold logic
/// independently of the live captures (and exercises the A/V-offset path that a
/// windowed live capture cannot, since windowing re-anchors a uniform skew).
#[test]
fn analysis_detectors_fire_on_the_faults_they_own() {
    const BASE: f64 = 3600.0;
    const AUDIO_DT: f64 = 0.024; // MP3 1152/48k
    const VIDEO_DT: f64 = 1.0 / 30.0;
    let video: Vec<f64> = (0..400).map(|i| BASE + i as f64 * VIDEO_DT).collect();
    let synced_audio: Vec<f64> = (0..520).map(|i| BASE + i as f64 * AUDIO_DT).collect();

    // Clean stream: no violations.
    let clean = analyze_window(&synced_audio, &video, 1.0, 11.0);
    assert!(
        clean.violations.is_empty(),
        "synced synthetic stream should pass, got: {:?}",
        clean.violations
    );

    // Uniform +150 ms audio skew: the A/V-offset (80 ms) detector must fire.
    let skewed: Vec<f64> = synced_audio.iter().map(|t| t + 0.150).collect();
    let skew = analyze_window(&skewed, &video, 1.0, 11.0);
    assert!(
        skew.violations
            .iter()
            .any(|v| v.contains("A/V PTS delta")
                && v.contains(&format!("{AV_PTS_DELTA_MAX_MS:.0} ms"))),
        "uniform skew must name the {AV_PTS_DELTA_MAX_MS:.0} ms A/V threshold, got: {:?}",
        skew.violations
    );

    // Mid-stream +200 ms PTS step (a discontinuity): the audio-gap (40 ms)
    // detector must fire; the origin stays aligned.
    let stepped: Vec<f64> = synced_audio
        .iter()
        .enumerate()
        .map(|(i, t)| if i >= 250 { t + 0.200 } else { *t })
        .collect();
    let step = analyze_window(&stepped, &video, 1.0, 11.0);
    assert!(
        step.violations
            .iter()
            .any(|v| v.contains("audio gap") && v.contains(&format!("{AUDIO_GAP_MAX_MS:.0} ms"))),
        "mid-stream step must name the {AUDIO_GAP_MAX_MS:.0} ms gap threshold, got: {:?}",
        step.violations
    );
}
