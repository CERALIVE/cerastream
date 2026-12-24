# Synthetic fallback timing [PARTIAL]

## On-demand test pictures [EXISTS, host tests only]

The moving ball (`a`) and the colour bars (`b`) draw and convert nothing until they are
picked, and stop again once the program shows something else. Black standby always runs: a
program that lost its last camera has to show it at once. `engine/pattern.rs` owns the two
pictures. While idle their elements are locked in NULL, also after a start that was called off
before any of them ran; their inputs on the switch stay linked, so both stay listed and
selectable. Neither is ever chosen automatically.

**A live switch to a test picture** (`session_switch.rs::select_input`) keeps the program on
what it shows and cuts once its own timeline reaches the first frame of the picture, not when
that frame arrives. The switch plays every input late by the session's latency, 825 ms in the
SRT host test. An early cut would show one frame and then hold it for that long. A picture
that delivers nothing within two seconds, or reports an error, fails the request and stops.
The program stays where it is.

| Meanwhile | What happens |
|---|---|
| The input on air is lost | The usual loss rule: the best other camera, else black at once. |
| The camera on air is attached but silent | It has 500 ms from the pick. Then it is lost for want of a signal (`pattern/cover.rs`), and the same rule applies: another camera, else black. It is listed as degraded and comes back through the usual rejoin, once it delivers. |
| The RTMP input on air is silent | Black after the same 500 ms, with a notice. The input returns by itself once it plays again, also after the request failed, and `network_auto_resume` is `true` until then. |
| The SRT input on air is silent | Its own 1.5 s rule. |
| The output behind the switch is blocked | Nothing. The frame that is stuck in the input shows that this one still delivers. |
| Another input is picked | The new choice wins. The first request answers `cerastream.state.start_cancelled`. |
| The same picture is picked again | Both requests share one start. |
| Stop, or a new graph | The request ends with it. |

**A graph that launches on a test picture** shows black until the first frame, and proves the
program again at that cut. If the picture fails, the stream stays on black with a
`capture_video_error`; black never confirms settings. Only the first attempt of a settings
change is refused instead, because it has a working stream to go back to. Its rollback is not:
a test picture must not end a live stream.

Starting and stopping run on one native worker per picture, outside the engine lock, in steps
that register with the graph's Stop fence. The input on the switch closes first, and no step
waits for the frame in there. That frame can wait for the whole latency, or for a blocked
output that only the teardown frees. `capture_rebind/removal.rs::close_off_air` flushes the
input, tries its stream lock and gives up at once if a frame still holds it; the worker tries
again 2 ms later. One flush is not enough: the switch ends the wait that exists at that moment,
and a frame that is just entering begins to wait after it. Stop ends the worker's tries and
does not wait for them. What a blocked output still holds then costs the clean end of the
stream, not the Stop ([session retirement](session-retirement.md)).

Host coverage: `engine/tests/patterns.rs`, `engine/tests/pattern_launch.rs`, the SRT cadence
test in `srt_ingest_standby.rs`, the Stop tests in `srt_stop_tail.rs` and the RTMP tests in
`rtmp_ingest.rs`. A board has not run it.
There, count RGA jobs and the `videotestsrc` threads with a camera on air (none for either
picture), then switch camera, ball, bars, camera and check that the output keeps its cadence.

The silent SMPTE-switch starvation recorded during the RK3588 allocation work
reproduces on a development host with two synthetic sources and a software
encoder. The production synthetic-leg builder now timestamps completed frames
against the pipeline clock before rate normalization. **Fixed and tested locally;
hardware confirmation remains outstanding.** No allocation-router, capture,
GStreamer/plugin source, package pin, or release change is part of this fix.

## What the pinned switch actually does

References below are to `utils/fallbackswitch/src/fallbackswitch/imp.rs` in
[the exact device pin](https://github.com/GStreamer/gst-plugins-rs/blob/07ea11aaa3bdca8c983cc2bfb7573a83da3b0f5b/utils/fallbackswitch/src/fallbackswitch/imp.rs),
as selected by `ci/cross/target-suite.env`.

- **311–329:** scheduling uses DTS when present, otherwise PTS, converted through
  the pad's TIME segment. The end timestamp includes the buffer duration.
- **333–374:** the clock target is `base_time + running_time + extra_time`.
  A target already behind the clock skips the wait; **that alone does not drop
  the buffer**.
- **443–458, 1374–1399:** in manual mode, setting `active-pad` changes the active
  pad immediately and cancels that pad's pending wait. It does not require a
  healthy/caught-up candidate and does not reset the output timestamp floor.
  Automatic mode ignores manual property writes.
- **774–814:** an active pad waits for buffer start plus upstream/configured
  latency; an inactive pad normally waits for buffer end plus upstream latency,
  configured latency, and timeout. Raw inactive buffers whose end precedes the
  output floor are dropped before waiting.
- **847–860:** after the wait, a selected raw buffer whose **start** precedes
  `output_running_time` is dropped with a successful flow return, not a bus error.
  This is the historical failure's decisive branch.
- **460–475, 547–592, 820–827:** a timeout advances the output floor even in
  manual mode. There it marks `timed_out` without choosing a replacement.
  Remaining inactive input traffic can arm later timeouts, advancing the floor
  again while a selected slow producer is trying to catch up.
- **376–422, 484–514, 702–729:** health requires `pad_time + timeout > now` and,
  when a global timeout exists, `pad_time <= global_timeout`. Automatic selection
  uses the healthy lowest-numbered priority at timeout, or incoming-buffer
  priority/timed-out/immediate-fallback conditions. These automatic promotion
  rules are not the manual actuator used by cerastream.
- **1189–1219:** queried live upstream latency is the maximum reported minimum,
  raised by `min-upstream-latency` if needed. Configured `latency` is additional.

## Production topology and cause

`engine/build.rs` adds both synthetic legs after capture/network inputs:
`a` uses ball, `b` uses SMPTE. `engine/pipeline.rs::build_leg` builds:

```text
videotestsrc is-live=true
  → source caps (UHD ball only)
  → rgaconvert (RK3588) OR videoconvert → videoscale (portable)
  → videorate → fixed output caps → queue → fallbackswitch sink
```

### UHD test pattern [PARTIAL: host only]

On an Orange Pi 5+, the 2160×3840 test pattern delivered about 15 distinct
pictures per second even when the encoded stream carried 60 frames per
second. The source had no size limit before conversion. Drawing the ball
on a full UHD canvas costs time even though most of the frame is black.

For 3840×2160 or 2160×3840, the moving ball now requests 1280×720 or
720×1280 at the program rate. This cuts the source pixel count to
one ninth. The scaler triples both axes so the marker stays round and
appears larger. SMPTE and black standby keep their original graphs.
The timing probe still stamps completed frames. To qualify motion on
hardware, count distinct received pictures, not just output timestamps:
`videorate` can repeat a late picture even at the requested output rate.

### Synthetic timestamps

The sources share the program pipeline's clock/base time. A cold test
picture starts with `videorate` skipping to the first timestamp rather
than filling from time zero. `engine/encode.rs`
sets `auto-switch=false` and the policy timeout. Initial selection is an explicit
`active-pad` write; operator and recovery actuators also write that property.
The fixed caps normalize geometry/rate/format, not wall-clock source timestamps.

In GStreamer 1.26.2, `gst_video_test_src_fill` computes PTS from frame count and
framerate (`gstvideotestsrc.c:1309–1317,1351–1391`). `is-live=true` enables live
state/clock behavior; it does not make an overloaded producer skip its nominal
frame timeline. Inactive-pad waits can backpressure the finite queue, and slow
rendering can keep the synthetic timeline permanently behind the output floor.

The saved board trace had selected SMPTE at process time 1.483 s. Its next buffer
started at 0.350350 s against a 1.384716666 s output floor and was dropped.
Its upstream input to videorate was already behind: PTS 0.371655586 s at process
time 1.486 s. Subsequent 16.683 ms PTS increments took roughly 20.5 ms each.
This proves lag and slow timeline advancement, not the precise distribution of
CPU rendering, RGA, allocation, and queue costs on that board.

`do-timestamp=true` is not a PTS repair here. `GstBaseSrc::do_sync` fills missing
DTS from running time but preserves an already-valid PTS
(`gstbasesrc.c:2409–2429`). The source has already supplied frame-count PTS.
Increasing the switch timeout or latency would not correct sustained timeline
drift; changing automatic promotion policy would violate sticky selection.

## Local reproduction and fix

`engine/tests/fallback_timing.rs` uses two real `videotestsrc` producers, the
production `build_leg` for the fallback, the real switch, and `x264enc`/appsink.
At 320×240/60 fps, a deliberate 25 ms per-buffer producer delay models generation
below the negotiated rate without needing 4K rendering or real HDMI. The primary
advances for 120 encoded samples, then the fixture selects the running fallback.
The output queue is bounded to one buffer so old primary output cannot satisfy
the post-switch assertion.

Before the fix, SMPTE produced `no encoded frame: []` after the five-second
receive bound. A trace using the **unmodified pinned 0.14.5-07ea11a plugin** shows
selected PTS 1.300 s behind output 1.983333333 s, then recurring timeouts while
raw buffers continue to be dropped. The same symptom also reproduced with the
host's ambient newer plugin. Local runtime is GStreamer **1.28.6**, not a claim of
Trixie 1.26.2 execution or RK3588 validation.

The fix installs one BUFFER probe at the synthetic leg's videorate input, after
conversion/scaling and before its queue. It maps current pipeline running time
back through the actual TIME segment into PTS, clears raw DTS, and lets the
existing videorate duplicate/drop to the target cadence. Only the buffer header
is made writable; no pixel map/copy, pool change, new thread, or extra element is
introduced. The callback holds a weak pipeline reference, avoiding an ownership
cycle. No clock/segment during teardown leaves the buffer unchanged.

Regression cases cover slow SMPTE, slow ball, three healthy round-trip switches,
and retained-buffer memory identity across timestamp rewriting. Changing only
the PTS assignment back to the old timestamp makes both slow-source tests fail
with the exact silent starvation and the timestamp assertion fail; the healthy
control still passes. Restoring clock PTS restores progress.

Run the hardware-independent regression with:

```sh
cargo test -p cerastream --bin cerastream fallback_timing -- --nocapture
```

To test the release pin rather than an ambient plugin, build the unmodified
`gst-plugin-fallbackswitch` at the commit in `ci/cross/target-suite.env`, point
`GST_PLUGIN_PATH` to its build directory and use a private `GST_REGISTRY`.
Check `gst-inspect-1.0 fallbackswitch` for the actual filename/version first.

## Deferred board confirmation

### Local gate result (2026-09-06)

The final complete Rust-suite attempt with WebRTC enabled returned **1,305 passed,
one failed, eight existing ignored** (260.507 s). The remaining failure is
`e2e_lifecycle_stream_bitrate_switch_stop_clean`, at `e2e_stream.rs:175`: the
engine does not exit successfully within the SIGTERM wait. It reproduces with
the entire timing probe removed and production code unchanged from the base
commit (71.26 s single-test run). This investigation does not fix or fully
diagnose that baseline shutdown failure. **The full gate is not green.**

The final restored fix passes all four new regressions (3.50 s), workspace build,
workspace/all-targets Clippy with WebRTC and warnings denied, rustfmt, production
unwrap audit, doctests, and changed-Rust-file LSP error checks. Bindings under
Bun 1.4.0: 168 tests pass; lint, typecheck and build pass. No existing test was
removed, weakened, or newly ignored.

The full suite ran inside local user/PID/network/IPC namespaces with private
`/dev`, `/sys`, `/run`, and `/tmp`; the only non-loopback interface was a dummy
interface with no external route, used for host ICE gathering. The host lacked
`avdec_h264` and `voaacenc`, so unmodified packaged plugins and the AAC library
were extracted into local test storage, not installed globally. The initial
incomplete-environment run had four failures; supplying those plugins and the
dummy interface resolved decodebin and both ICE failures, but not shutdown.

### Independent released-tree check (2026-09-06)

A fresh detached worktree at released commit
`5261ecc403827504b6a8385f3bc254c368825317` was verified clean and compiled into
its own new target directory, without copying or reverting any candidate source.
With the same pinned switch plugin and isolated host environment, both runs of
`cargo test -p cerastream --test e2e_stream --features webrtc --locked --offline -- --nocapture`
failed at the same SIGTERM assertion (`None` versus `Some(0)`):

- `CERASTREAM_E2E_SECS=5`: 16.10 s total.
- `CERASTREAM_E2E_SECS` unset (60-second soak): 71.53 s total.

The short soak therefore does **not** avoid the baseline failure on this host.
This proves independence from the timing fix, not a root cause or a prediction
of GitHub runner behavior. No test assertion, shutdown budget or ignore changed.

The candidate's complete default-feature PR-fast run,
`CERASTREAM_E2E_SECS=5 cargo nextest run --all --locked --offline --profile ci --no-fail-fast`,
returned 1,297 passed, the same one failed, and eight existing ignored (91.647 s).
All four new timing regressions passed; the shutdown test failed on each of its
three configured attempts. Workspace build, all-targets WebRTC Clippy, rustfmt,
doctests, unwrap audit and both changed Rust files' LSP checks passed again.
These local results are not a full-green gate claim; PR CI is judged separately.

### Still unqualified

No physical hardware was contacted. The original ignored
`hardware_switch_to_smpte_remains_productive` remains unchanged and unqualified.
Its hand-built launch graph does not invoke the production `build_leg`, so it
also does not acquire this fix automatically: a future authorized board drill
must exercise the updated production builder or explicitly reconcile that
fixture before using it to judge the fix.

Still owed: actual HDMI → each synthetic fallback → HDMI, H.264/H.265, preview
idle/active, real DMA-BUF/VideoMeta continuity and sustained receiver output on
the device's GStreamer 1.26.2 stack. Local header/memory-identity coverage is not
proof of MPP import or hardware cadence. The earlier allocation-router release
evidence and the unrelated intermittent receiver-cutoff finding are unchanged.
