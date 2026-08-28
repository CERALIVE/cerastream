//! Task 25 evidence generator for the input-switching engine.
//!
//! Two scenarios, selected by `--failover`:
//!
//!   * **soak** (default) — `cargo run --example switch-soak -- --switches 20
//!     --interval 3`: drives N manual switches between two live `videotestsrc`
//!     legs through a real `fallbackswitch` + `x264enc`, measuring the
//!     `switch_gap_ms` at the switch src pad for every switch. PASS iff every gap
//!     ≤ 67 ms (2 frames @ 30 fps) and the bus stays error-free.
//!   * **failover** — `... --failover`: starves the active leg (a root-free stand-in
//!     for a yanked capture device — see note below), lets `fallbackswitch` mark it
//!     unhealthy, fails over via the engine, confirms output keeps flowing, then
//!     returns the source and confirms the program does **not** switch back.
//!
//! The report is written to stdout (redirect into the evidence file) and, if
//! `--out <path>` is given, to that path too. No evidence path is hard-coded — the
//! example never reaches above its repo (Rule D).

#[cfg(not(feature = "gst"))]
fn main() {
    eprintln!("switch-soak requires the `gst` feature");
    std::process::exit(2);
}

#[cfg(feature = "gst")]
fn main() {
    std::process::exit(imp::run());
}

#[cfg(feature = "gst")]
mod imp {
    use std::fmt::Write as _;
    use std::time::{Duration, Instant};

    use cerastream_core::switching::graph::SwitchGraph;
    use cerastream_core::switching::{SwitchEngine, SwitchEvent, SwitchPolicy};

    const FRAME_BUDGET_MS: f64 = 67.0;
    const OUTPUT_CAPS: &str = "video/x-raw,format=I420,width=640,height=480,framerate=30/1";

    struct Args {
        switches: usize,
        interval: f64,
        timeout_ms: u64,
        failover: bool,
        out: Option<String>,
    }

    fn parse_args() -> Args {
        let mut a = Args {
            switches: 20,
            interval: 3.0,
            timeout_ms: 200,
            failover: false,
            out: None,
        };
        let argv: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < argv.len() {
            match argv[i].as_str() {
                "--switches" => {
                    i += 1;
                    a.switches = argv
                        .get(i)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(a.switches);
                }
                "--interval" => {
                    i += 1;
                    a.interval = argv
                        .get(i)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(a.interval);
                }
                "--timeout-ms" => {
                    i += 1;
                    a.timeout_ms = argv
                        .get(i)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(a.timeout_ms);
                }
                "--out" => {
                    i += 1;
                    a.out = argv.get(i).cloned();
                }
                "--failover" => a.failover = true,
                other => eprintln!("ignoring unknown arg {other:?}"),
            }
            i += 1;
        }
        a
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

    fn build(timeout_ms: u64) -> Result<SwitchGraph, String> {
        gstreamer::init().map_err(|e| format!("gstreamer init: {e}"))?;
        SwitchGraph::builder(OUTPUT_CAPS)
            .timeout_ms(timeout_ms)
            .encoder(true)
            .add_test_pattern("a", "ball")
            .and_then(|b| b.add_test_pattern("b", "smpte"))
            .and_then(cerastream_core::switching::SwitchGraphBuilder::build)
            .map_err(|e| format!("build graph: {e}"))
    }

    pub fn run() -> i32 {
        let args = parse_args();
        let mut report = String::new();
        let pass = if args.failover {
            failover(&args, &mut report)
        } else {
            soak(&args, &mut report)
        };

        print!("{report}");
        if let Some(path) = &args.out {
            if let Err(e) = std::fs::write(path, &report) {
                eprintln!("could not write --out {path}: {e}");
            }
        }
        i32::from(!pass)
    }

    fn soak(args: &Args, r: &mut String) -> bool {
        let _ = writeln!(r, "== Task 25 — input-switching soak ==");
        let _ = writeln!(r, "host gstreamer: {}", gstreamer::version_string());
        let graph = match build(args.timeout_ms) {
            Ok(g) => g,
            Err(e) => {
                let _ = writeln!(r, "SETUP FAILED: {e}");
                return false;
            }
        };
        if let Err(e) = graph.play(Duration::from_secs(5)) {
            let _ = writeln!(r, "PLAY FAILED: {e}");
            return false;
        }
        let _ = writeln!(
            r,
            "graph: videotestsrc(ball|smpte) -> caps[{OUTPUT_CAPS}] -> fallbackswitch(auto-switch=false, timeout={}ms) -> x264enc(superfast,zerolatency) -> h264parse -> fakesink",
            args.timeout_ms
        );
        let _ = writeln!(
            r,
            "plan: {} switches, {:.1}s interval, budget {FRAME_BUDGET_MS}ms (2 frames @30fps)\n",
            args.switches, args.interval
        );

        if !wait_until(Duration::from_secs(5), || graph.buffers() > 15) {
            let _ = writeln!(r, "FAILED: no output during warmup");
            return false;
        }

        let interval = Duration::from_secs_f64(args.interval);
        let _ = writeln!(r, "idx  target  gap_ms   frames  verdict");
        for i in 0..args.switches {
            let target = if i % 2 == 0 { "b" } else { "a" };
            if let Err(e) = graph.set_active(target) {
                let _ = writeln!(r, "FAILED at switch {i}: {e}");
                return false;
            }
            if !wait_until(Duration::from_secs(2), || graph.switch_settled()) {
                let _ = writeln!(r, "FAILED: switch {i} -> {target} produced no buffer");
                return false;
            }
            if let Some(s) = graph.samples().last() {
                let frames = s.gap_ms / (1000.0 / 30.0);
                let verdict = if s.gap_ms <= FRAME_BUDGET_MS {
                    "PASS"
                } else {
                    "FAIL"
                };
                let _ = writeln!(
                    r,
                    "{:>3}  {:<6}  {:>6.2}  {:>5.2}   {verdict}",
                    s.index, s.target, s.gap_ms, frames
                );
            }
            std::thread::sleep(interval);
        }

        let samples = graph.samples();
        let max_gap = samples.iter().fold(0.0_f64, |m, s| m.max(s.gap_ms));
        let over = samples
            .iter()
            .filter(|s| s.gap_ms > FRAME_BUDGET_MS)
            .count();
        let errors = graph.drain_bus_errors();
        graph.stop();

        let _ = writeln!(r);
        let _ = writeln!(
            r,
            "SUMMARY switches={} measured={} max_gap={max_gap:.2}ms over_budget={over} buffers={} bus_errors={}",
            args.switches,
            samples.len(),
            graph.buffers(),
            errors.len()
        );
        for e in &errors {
            let _ = writeln!(r, "  bus error: {e}");
        }
        let pass = samples.len() == args.switches
            && over == 0
            && errors.is_empty()
            && max_gap <= FRAME_BUDGET_MS;
        let _ = writeln!(r, "VERDICT: {}", if pass { "PASS" } else { "FAIL" });
        pass
    }

    fn failover(args: &Args, r: &mut String) -> bool {
        let _ = writeln!(r, "== Task 25 — failover policy ==");
        let _ = writeln!(r, "host gstreamer: {}", gstreamer::version_string());
        let _ = writeln!(
            r,
            "NOTE: the active source's death is simulated root-free by starving its\n\
             leg (a drop-gate), which drives the leg's fallbackswitch is-healthy to\n\
             false after `timeout` — the same signal a v4l2 device removal produces.\n\
             On a host with passwordless root the equivalent is:\n\
               modprobe v4l2loopback video_nr=10 exclusive_caps=0 ; <feed> ;\n\
               modprobe -r v4l2loopback   # mid-stream -> DeviceRegistry SourceLost\n"
        );

        let graph = match build(args.timeout_ms) {
            Ok(g) => g,
            Err(e) => {
                let _ = writeln!(r, "SETUP FAILED: {e}");
                return false;
            }
        };
        if let Err(e) = graph.play(Duration::from_secs(5)) {
            let _ = writeln!(r, "PLAY FAILED: {e}");
            return false;
        }

        let mut engine = SwitchEngine::new(SwitchPolicy::with_timeout(args.timeout_ms));
        for id in ["a", "b"] {
            if let Err(error) = engine.add_source(id) {
                let _ = writeln!(r, "SETUP FAILED: add source {id}: {error}");
                return false;
            }
            if let Err(error) = engine.pre_rolled(id) {
                let _ = writeln!(r, "SETUP FAILED: pre-roll source {id}: {error}");
                return false;
            }
        }
        if let Err(error) = engine.switch_to("a") {
            let _ = writeln!(r, "SETUP FAILED: select source a: {error}");
            return false;
        }
        let _ = writeln!(
            r,
            "policy: failover_timeout={}ms, fallback=next-priority, auto_switch_back={}",
            engine.policy().failover_timeout_ms,
            engine.policy().auto_switch_back
        );

        if !wait_until(Duration::from_secs(5), || {
            graph.buffers() > 15 && graph.leg_is_healthy("b") == Some(true)
        }) {
            let _ = writeln!(r, "FAILED: standby never healthy");
            return false;
        }
        let _ = writeln!(
            r,
            "\ninitial: active={:?} a_healthy={:?} b_healthy={:?} buffers={}",
            graph.active_id(),
            graph.leg_is_healthy("a"),
            graph.leg_is_healthy("b"),
            graph.buffers()
        );
        let before = graph.buffers();

        let kill = Instant::now();
        graph.start_dropping("a");
        let detected = wait_until(Duration::from_millis(args.timeout_ms + 500), || {
            graph.leg_is_healthy("a") == Some(false)
        });
        let detect_ms = kill.elapsed().as_secs_f64() * 1000.0;
        if !detected {
            let _ = writeln!(r, "FAILED: active leg never went unhealthy");
            return false;
        }
        let _ = writeln!(
            r,
            "killed active 'a' (starved leg); fallbackswitch is-healthy=false after {detect_ms:.0}ms (timeout={}ms)",
            args.timeout_ms
        );

        let events = match engine.source_lost("a") {
            Ok(e) => e,
            Err(e) => {
                let _ = writeln!(r, "FAILED: engine.source_lost: {e}");
                return false;
            }
        };
        let _ = writeln!(r, "engine events (in order):");
        for e in &events {
            let _ = writeln!(r, "  {}", fmt_event(e));
            if let SwitchEvent::SwitchOccurred { to, .. } = e {
                let _ = graph.set_active(to);
            }
        }
        let lost_idx = events
            .iter()
            .position(|e| matches!(e, SwitchEvent::SourceLost { .. }));
        let switch_idx = events
            .iter()
            .position(|e| matches!(e, SwitchEvent::SwitchOccurred { .. }));
        let ordered = matches!((lost_idx, switch_idx), (Some(l), Some(s)) if l < s);

        let continued = wait_until(Duration::from_millis(args.timeout_ms + 67), || {
            graph.buffers() > before + 2
        });
        let _ = writeln!(
            r,
            "\nafter failover: active={:?} (engine={:?}) output_continued={} (+{} buffers)",
            graph.active_id(),
            engine.active(),
            continued,
            graph.buffers().saturating_sub(before)
        );

        graph.stop_dropping("a");
        let recovered_health = wait_until(Duration::from_secs(3), || {
            graph.leg_is_healthy("a") == Some(true)
        });
        if let Err(error) = engine.source_reattached("a") {
            let _ = writeln!(r, "RECOVERY FAILED: reattach source a: {error}");
            return false;
        }
        let rec_events = match engine.pre_rolled("a") {
            Ok(events) => events,
            Err(error) => {
                let _ = writeln!(r, "RECOVERY FAILED: pre-roll source a: {error}");
                return false;
            }
        };
        let recovered = rec_events
            .iter()
            .any(|e| matches!(e, SwitchEvent::SourceRecovered { id } if id == "a"));
        let _ = writeln!(
            r,
            "source 'a' returned: health_restored={recovered_health} SourceRecovered={recovered} active={:?} (engine={:?})",
            graph.active_id(),
            engine.active()
        );

        // Capture the live active selection BEFORE teardown: once the pipeline is
        // NULL the fallbackswitch `active-pad` no longer resolves.
        let graph_active = graph.active_id();
        let errors = graph.drain_bus_errors();
        graph.stop();

        let sticky = engine.active() == Some("b") && graph_active.as_deref() == Some("b");
        let _ = writeln!(r);
        let _ = writeln!(
            r,
            "SUMMARY ordered(SourceLost<SwitchOccurred)={ordered} output_continued={continued} recovered={recovered} no_auto_switch_back={sticky} bus_errors={}",
            errors.len()
        );
        let pass = ordered && continued && recovered && sticky && errors.is_empty();
        let _ = writeln!(r, "VERDICT: {}", if pass { "PASS" } else { "FAIL" });
        pass
    }

    fn fmt_event(e: &SwitchEvent) -> String {
        match e {
            SwitchEvent::StateChanged { id, from, to } => {
                format!("StateChanged   {id}: {from} -> {to}")
            }
            SwitchEvent::SwitchOccurred { from, to, reason } => {
                format!("SwitchOccurred {from:?} -> {to} ({})", reason.id())
            }
            SwitchEvent::SourceLost { id } => format!("SourceLost     {id}"),
            SwitchEvent::SourceRecovered { id } => format!("SourceRecovered {id}"),
            SwitchEvent::FailoverUnavailable { lost } => {
                format!("FailoverUnavailable lost={lost}")
            }
        }
    }
}
