# Capture-probe and live-graph allocation contracts

Status: **PARTIAL overall — probe/router/preview/start fixes implemented; both
real UI codec trials now pass continuous 60-second receiver delivery. The earlier
intermittent SRT/receiver cutoff remains unexplained, not a confirmed product or
harness bug. The owner accepts that observation as non-blocking for release
preparation. SMPTE switching has a separate local timing fix, still awaiting
hardware confirmation; see [the timing investigation](synthetic-fallback-timing.md).**

`engine/encode.rs::leg_output_caps` supplies normalization caps to the initial
capture probe, live capture legs and rebinds. It emits bare
`video/x-raw,format=NV12` for the installed MPP importer's mappable DMA-BUF path.
The caps feature defaults to `memory:SystemMemory`; actual DMA-BUF-backed
buffers may still be negotiated through a downstream allocation pool.

The production probe in `engine/capture.rs::probe_capture_leg_spec` terminates
the capture chain at an appsink and requires a real sample. It installs no
custom allocation-query handler, and its sink supplies no encoder pool.
`capture/hdmirx.rs::build` preserves the requested output features while adding
the receiver's geometry and colorimetry.

The installed `rgaconvert` implementation deliberately creates its own dma-heap
pool only when its negotiated output is not SystemMemory and no downstream
DMA-BUF pool is available (`gstrgaconvert.c::gst_rga_convert_decide_allocation`,
line 820 in the `.2` release source). Thus bare caps plus an appsink take the
parent allocator's system-memory path. The first conversion then refuses that
buffer rather than silently staging it on the CPU.

`capture/probe_caps.rs::for_sink` adapts a clone of the linear capture graph for
the probe's different downstream allocation context. Only raw SystemMemory
alternatives in caps filters after `rgaconvert` request `memory:DMABuf`; other
memory/metadata features, media types, dimensions, rate and colorimetry stay
intact. Source-side negotiation and software graphs are unchanged, and the
original graph is never rewritten. The production probe calls this adapter
before realization. No custom appsink allocation handler, additional encoder,
duplicate allocator or CPU-copy flag is introduced.

Changing the shared live caps instead was tested and **rejected**: it passed
the capture probe but failed the real program link with `Pads do not have common
format`. That attempt is retained as evidence, not part of the fix. Explicit
DMA-BUF caps are not interchangeable with the installed MPP importer's ordinary
caps merely because its actual buffers are DMA-BUFs.

## Regression evidence

The always-run test
`engine::capture::allocation_tests::encoderless_probe_requests_dmabuf_without_changing_the_live_graph`
failed before the adapter with bare NV12 caps and passes afterwards. It checks
parsed features and preservation of the original graph. Separate controls keep
software graphs unchanged and pin the existing live MPP-compatible caps. No
documentation wording is used as a test oracle.

The hardware-only test
`engine::capture::allocation_tests::hdmi_capture_probe_produces_a_frame_without_an_encoder_pool`
requires an explicit `BOARD_HDMI_DEVICE`, builds the real HDMI graph and drives
the production appsink probe. It fails before the fix with
`Unavailable(NegotiationFailed)` and passes afterwards with `Playable` on the
Orange Pi, real 3840×2160p59.94 HDMI and installed plugin
`1.14.4+ceralive.2`. No downstream encoder is included. The test is explicitly
ignored in hardware-free CI; run it on an eligible board with:

```sh
BOARD_HDMI_DEVICE=/dev/hdmirx <arm64-test-binary> --ignored --exact \
  engine::capture::allocation_tests::hdmi_capture_probe_produces_a_frame_without_an_encoder_pool \
  --nocapture
```

An independent 30-frame real-capture A/B retained identical format, geometry and
colorimetry: bare caps failed, `(ANY)` still selected bare caps and failed, and
explicit DMA-BUF caps completed. A missing dma-heap or an appsink callback was
therefore not the cause. Probe success alone does not establish that every
consumer downstream in the complete program accepts that memory feature.

## Probe-only candidate UI validation — historical failure

On 2026-09-06, the scoped candidate passed the real HDMI capture preflight and
linked the live capture leg successfully. Both UI-driven 4K59.94 codec starts
then failed the full program's PLAYING transition. The live HDMI converter
`capleg:/dev/video0:2` and the two fallback converters received system-memory
output buffers behind the input switch/preview tee and refused them. The probe
converter's teardown reported zero dropped/fallback/rejected frames, while the
live converters reported drops. This is a second allocation boundary, not a
regression to the original capture-probe failure.

No 60-second stream or positive receiver frame/bitrate result is claimed. The
original engine executable was restored with its exact pre-test hash, the
temporary diagnostics and rollback timer were removed/stopped, and the board
was returned idle with its original UI selections. Kernel, plugin, RAUC state
and credentials were unchanged. The full live-graph allocation/import contract
needs resolution before this is treated as an end-to-end streaming fix.

## Query-only characterization — 2026-09-06

`crates/cerastream/tests/allocation_characterization.rs` constructs the installed
stock routing elements without a source or any media buffers. The encoder is
started through PAUSED before querying its sink pad directly. The switch uses
`auto-switch=false` and an explicitly selected requested pad; its other pad is
inactive. The three downstream shapes are switch → queue → encoder, that shape
with a one-output tee before the encoder, and the tee with its second output
connected to the closed valve → leaky queue → RGA → 640×360 NV12 → H.264 encoder
→ parser → appsink preview branch. The test sinks disable asynchronous preroll
so no buffer is needed to construct the query fixture. It does not call the
production session builder or the deferred `PreviewLeg::from_pipeline` path.

The board ran GStreamer 1.26.2, `fallbackswitch` 0.14.5-07ea11a (the pinned
`07ea11aaa3bdca8c983cc2bfb7573a83da3b0f5b` source), and
`gstreamer1.0-rockchip-ceralive` 1.14.4+ceralive.2. All rows below were observed
for both `mpph264enc` and `mpph265enc`, at 1920×1080 and 3840×2160, with bare
NV12 progressive caps, 60000/1001 and BT.709. This is an allocation request for
that layout, not a capture of the HDMI port's signal or pixels.

| Query route | Answer | Pool and allocator |
|---|---|---|
| Direct encoder sink, twice | true / true | Distinct `GstVideoBufferPool` objects, same encoder-owned `GstMppAllocator` |
| Active switch input, no tee | true | Real MPP pool and allocation-parameter entry survive |
| Inactive switch input, every topology | false | No proposal |
| Active input through one-output tee | true | NULL pool; size/minimum survive, allocator entry absent |
| Active input through tee with closed preview branch | false | Whole aggregate rejected, not a successful NULL-pool response |

The retained responses print pool identity/configuration, allocator identity and
parameters, video alignment/options, and allocation metadata. Both direct
responses remain alive during the identity comparison, so object-address reuse
cannot masquerade as pool sharing. The test asserts that direct queries work,
caps remain unchanged and consecutive direct pools differ; the other responses
are characterization observations, not router regression tests.

Direct proposals carried query `min=2,max=0`, zero allocator flags/alignment/
prefix/padding, `GstBufferPoolOptionVideoAlignment` and `GstVideoMetaAPI` padding
parameters. At both tested geometries all padding/stride-alignment fields were
zero; do not assume the historical 1080→1088 description applies to this
proposal. Sizes were 3,110,400 and 12,441,600 bytes. The pool configuration's own
minimum was zero, distinct from the query's minimum of two. No pool was activated
or acquired: an allocator proposal is not yet proof of DMA-BUF-backed delivery.

### The closed valve is an additional query barrier

The two predicted switch/tee barriers are confirmed, but the full preview shape
adds a third refusal. GStreamer 1.26.2 `gst_valve_query()` contains:

```c
if (GST_QUERY_IS_SERIALIZED (query) && g_atomic_int_get (&valve->drop))
  return FALSE;
```

ALLOCATION is **downstream and serialized**, not upstream. Tee aborts its
aggregate when the preview peer refuses. A blanket requirement that the existing
full tee query succeed would reject every idle-preview start. The router instead
validates the supported consumer topology independently of valve state, then
queries the program encoder directly. The closed valve neither authorizes an
otherwise incompatible consumer nor invalidates a compatible one.

Pinned references:
- [fallbackswitch sink query](https://github.com/GStreamer/gst-plugins-rs/blob/07ea11aaa3bdca8c983cc2bfb7573a83da3b0f5b/utils/fallbackswitch/src/fallbackswitch/imp.rs#L1148-L1175)
- [tee query aggregation](https://github.com/GStreamer/gstreamer/blob/1.26.2/subprojects/gstreamer/plugins/elements/gsttee.c)
- [valve serialized-query refusal](https://github.com/GStreamer/gstreamer/blob/1.26.2/subprojects/gstreamer/plugins/elements/gstvalve.c)
- [videorate allocation handling](https://github.com/GStreamer/gstreamer/blob/1.26.2/subprojects/gst-plugins-base/gst/videorate/gstvideorate.c)

The initial characterization stopped here because the two-barrier description
needed this correction. The later router round below preserves the probe adapter
and addresses query routing separately. The deferred preview-leg recovery issue
was not modified.

Run the characterization executable only on an idle eligible board:

```sh
BOARD_ALLOCATION_CHARACTERIZATION=1 timeout 45 <arm64-characterization-test> \
  --ignored --exact characterize_stock_switch_and_tee_allocation --nocapture
```

The expanded board matrix completed 12 topology/codec/geometry cells and 48
queries in 3.31 seconds. RGA reported zero fallback/dropped/layout-rejection
counters during query-fixture teardown, which is expected with **zero frames**
and is not streaming acceptance evidence. Neither installed service executable
was replaced or restarted by this characterization.

## Session-owned router — implementation and qualification, 2026-09-06

`engine/allocation_router/mod.rs` owns the probes and switch pad-added/pad-removed
handlers for one session. Installation precedes PLAYING. Only downstream PUSH
ALLOCATION queries are intercepted; caps, events and other queries retain their
existing path. Every accepted request queries the program encoder sink afresh:
there is no cached pool or cross-session proposal. A router-owned lock covers
that synchronous callback; `close()` drains it and refuses later requests before
normal teardown or failed-start cleanup drives the pipeline to NULL. It does
not acquire the preview director's mutex.

`contract.rs` admits the fixed switch → program queue → MPP encoder topology,
optionally with the known tee/valve/queue/RGA/NV12/H.264 preview branch.
The session passes in the exact size it spliced that branch at, for example
360×640 for a 1080×1920 program, and any other preview size is refused.
It rechecks saved edges, tee outputs and preview caps, never the valve's `drop`
property. `proposal.rs` checks fixed progressive NV12 caps, a real DMA-BUF
allocator and pool, sizes/bounds, allocator parameters, pool configuration and
consistent VideoAlignment/VideoMeta padding. Nonzero valid alignment is accepted;
the zero padding observed in the characterization is not hardcoded. The complete
fresh query structure, including its pool/parameter/meta entries, is transferred.

The two allocation domains stay distinct: each upstream producer obtains its
own fresh full-resolution pool A_i from the program encoder. The switch/tee
shares those buffers with the program encoder and the preview RGA input. Preview
RGA allocates its separate downscaled output B through its unchanged downstream
encoder path. No external plugin, stock switch/tee/valve, live caps feature,
preview allocation path or CPU-copy policy was changed.

### Portable regressions

All ten router regressions passed; the module is compiled in both the engine
test target and the dedicated integration target. Host allocator overrides are
test-only and do not establish hardware importability.

| Test (under `allocation_router::tests`) | Contract |
|---|---|
| `active_inactive_and_future_pads_get_fresh_complete_proposals` | Initial, inactive and newly requested inputs receive fresh complete proposals |
| `queries_before_start_and_after_close_never_reach_encoder` | Session lifetime fences callbacks |
| `incompatible_caps_and_changed_edges_are_refused` | Unsupported caps/topology do not receive a routed proposal |
| `pool_only_response_is_not_a_valid_proposal` | A pool without its allocator parameters is insufficient |
| `lifetime::non_allocation_queries_are_unchanged` | No interception of unrelated queries |
| `lifetime::close_drains_a_blocked_encoder_query` | Teardown waits for the deliberately blocked callback |
| `lifetime::a_new_session_does_not_reuse_a_previous_pool` | No cross-session pool reuse |
| `rate::videorate_preserves_the_full_proposal_and_increases_minimum` | Pool/allocator/meta survive; minimum increases from two to three |
| `validation::contradictory_video_meta_alignment_is_refused` | Conflicting padding is refused; captured failing-first assertion |
| `validation::consistent_nonzero_alignment_is_preserved` | Valid eight-row padding survives unchanged |

`engine/tests/preview_router.rs` builds the whole RK3588 session with its
preview branch for every shape, tier and match-feed preview size, on stand-in
Rockchip elements. It checks the routed pool's size and padding, and that a
transposed, undersized, misaligned or too small pool never reaches a producer.
It does not prove that the hardware accepts a size.

Recorded source gates: workspace/all-targets Clippy with WebRTC and warnings
denied, nextest **1295 passed / 8 skipped**, doctests and format passed. The ARM64
candidate built in the Trixie cross environment; its engine ELF requires at most
GLIBC 2.39 against the device ceiling of 2.41. That engine-only check is not the
two-ELF release gate, and no release was cut.

### Real hardware: bounded successes and an open switching failure

The explicitly gated `allocation_router` test executable ran on the Orange Pi
with real NV16 3840×2160p60000/1001 HDMI, colorimetry `2:4:7:1`, GStreamer 1.26.2
and Rockchip plugin `1.14.4+ceralive.2`.

- `hardware_router_serves_initial_inactive_and_rebound_pads` passed for both
  codecs with distinct real MPP pools. The first attempt exposed premature
  `GstDmaBufAllocator` type lookup before encoder startup; production now resolves
  that type when validating the actual proposal.
- `hardware_shared_buffers_survive_preview_toggles` passed both codecs in
  **3.76 seconds total**, with three open/close cycles each. Program import logs,
  GstMemory identity and VideoMeta size/stride/offset observations agree across
  producer output, switch, program input and preview input. The separate 640×360
  preview output reaches its encoder. Videorate retains the real MPP proposal
  with `min=3,max=0`; proposal observations advance 2 → 4 → 6 across opens.
- Both codecs' program encoder, preview encoder, preview RGA and two producer
  RGAs reported **fallback=0, dropped=0, layout-rejections=0** at normal teardown.
  These are short-fixture results, not the product trial's counters.
- RSS snapshots were 20508 → 20544 → 20580 kB for H.264 and
  21052 → 21088 → 21128 kB for H.265. This is not a long-running retention or
  leak qualification. Pointer/layout observations are not an independent
  FD/inode lifetime proof.
- The separate SMPTE-selection scenario failed with `no encoded frame: []`.
  Its trace shows fallback buffers judged late; causality remains unresolved.
  `hardware_switch_to_smpte_remains_productive` retains that hardware gate. Its
  separation from the preview-toggle test does not waive the failure.

The fixture toggles the valve directly, not the complete `SharedPreviewLeg`
NULL/restore lifecycle. Physical replug, prolonged pool retention, and the full
preview activation/deactivation locking path remain unqualified. The missing
`preview_convert` lookup in `PreviewLeg::from_pipeline()` remains deferred.

### Real UI H.265 trial: FAIL, followed by restoration

The temporary engine SHA-256 was
`fb2b0786615ca31adddfc33ed2b0486fc9a7751adc30c0697b77bc7762f8f660`.
It reported `2026.9.1+unknown` because cross-container worktree metadata was not
available; this is a manual validation artifact, not a releasable provenance stamp.

After correcting the browser harness to send RPC `path` as a string array and
`id` as a string, `streaming.setConfig` acknowledged HDMI 2160p59.94 H.265 at
5000 kbit/s maximum, targeting the local SRTLA receiver. The browser clicked the
actual Start button. At **11:25:23.933 UTC**, CeraUI reported
`is_streaming=true`. The program encoder logged initial `using imported buffer`
calls, establishing progress beyond the earlier system-memory refusal.

That was not continuity. At **11:25:26**, the engine withheld its watchdog for
`frames-not-advancing`; the receiver recorded registration/keepalives but zero
media bitrate. At **11:26:26**, systemd terminated PID 505380 with SIGABRT for
the watchdog timeout and restarted the candidate. CeraUI reported `stop_failed`
and its automatic restoration attempt later failed SRT connection with reason
16. No usable receiver recording or 60-second media pass was obtained. The
watchdog-killed session has no clean final converter-counter summary, so the
fixture's zero counters must not be substituted for missing product evidence.

The browser harness initially accepted any earlier `is_streaming=true` as a
start confirmation and merely waited 65 seconds; its zero exit code is **not a
pass oracle**. The saved status history and journals establish failure. Before
reuse it needs rolling continuity/production assertions and an independent
receiver gate. The current router candidate's H.264 UI trial was not run after
this failure; it remains unqualified despite passing the short hardware fixture.

At **11:27:47 UTC**, the original engine `2026.9.1+5cfa1ba` was restored and
verified against SHA-256
`05373c94941e7d57106d2f8e61d1292040da9e1ef88cac64ca28fbe42f8a176d`.
The original CeraUI executable hash remained
`8385bca5d09c73d8e7ca0c63b5e3a1543dd07e938ff49e9013cb24a5da97f980`.
The restored UI config compared byte-identically with its backup. Both services
were active, no `srtla_send` process remained, the debug override was removed
and the rollback timer was stopped. Host receiver services were stopped and
temporary board test executables removed. The backup and diagnostic logs were
retained. No RAUC/OTA, image pin, release, credential or Rock 5B+ change occurred.

Evidence is retained locally under
`test-results/opi-allocation-router-20260906/`: `unit-final.log`,
`alignment-red.log`, `final-clippy.log`, `final-nextest.log`,
`final-doctests.log`, `candidate-build.log`, `glibc.log`,
`hardware-query-green.log`, `hardware-preview-both.log`,
`hardware-switch-trace.log`, `h265-statuses.json`, `ui-h265-board.log` and
`receiver-journal.log`. Board journals use UTC; the host receiver journal shown
in that artifact uses UTC−05:00. Next work is to isolate the real session's
initial-import → zero-egress stall without conflating it with query routing,
then resolve the switching failure and rerun both product gates.

## Stall diagnosis — preview preroll blocks the program, 2026-09-06

This follow-up identifies the preceding round's unresolved zero-egress stall.
**No router or other production code was changed.** The excluded preview
recovery defect is now shown to block program startup, not just preview display.
Repair remains a separately authorized task; SMPTE switching was not exercised
or modified in this investigation.

### Hypotheses and distinguishing observations

The old `ui-h265.log` contains the malformed-RPC attempt, not the later stream
trial. The actual old encoder trace (`ui-h265-board.log:303–343`) finishes seven
packets through PTS 100.1 ms, then stops. It does not show a steadily encoding
stream merely missed by the receiver. Its three allocation proposals all occur
at negotiation, before those packets.

The unchanged candidate was temporarily redeployed with targeted GStreamer
`mppenc`, `aggregator`, `queue`, `appsink`, `basesink`, `videoencoder` and
`GST_SCHEDULING` logging. The same authenticated UI harness clicked Start and
Stop; it now labels its output diagnostic-only rather than treating elapsed
time as a pass. Four alternatives were distinguished:

| Hypothesis | Runtime finding |
|---|---|
| Router re-entry/lock convoy during playback | Three program proposals at process times 25.607995108, 25.611868978 and 25.615720389 s; none later in the blocked interval. Buffer chains subsequently run and the blocking wait is elsewhere. |
| Encoder or pool starvation without downstream backpressure | Refuted as the initiating stall: seven real encoded packets reach the mux video input; the seventh blocks in the mux's full input queue. |
| Missing audio prevents mux progress | Refuted: encoded AAC buffers reach the audio mux input too; it eventually blocks at PTS 152.100341 ms. |
| Transport/harness alone loses a healthy local stream | Refuted as the initiating stall: the mux's output thread is stuck in program-appsink preroll before any render/sample delivery. Receiver setup cannot cause that local state-transition wait. |

`stall-board.log` records the blocking chain directly (times are relative to
candidate process startup):

1. **25.602137346 s:** `preview_sink` begins an async state change. It never
   prerolls; its only later async completion is PAUSED→READY during teardown.
2. **25.735393852 s:** program `appsink` has received the mux's first output and
   posted its own PAUSED/async-done, but waits in
   `gst_base_sink_wait_preroll`: **`waiting in preroll for flush or PLAYING`**.
3. **25.830718694 s:** the encoder output thread waits in
   `gst_aggregator_pad_chain_internal` for `mux:sink_65` to consume a buffer;
   the pending video packet has PTS **100.1 ms**.
4. **25.860165586 s:** audio similarly waits on `mux:sink_66`, pending PTS
   **152.100341 ms**. Both inputs are backed up, not absent.
5. **62.908852623 s:** Stop finally interrupts program preroll by flushing it.
   The mux returns `flushing`, and both input waits wake. The program appsink
   spent **37.173458771 seconds** in that one wait, with no render/dequeue log.

The encoder stops because its output path is backpressured. The router does not
participate in that wait: `allocation_router/mod.rs:83–95` only intercepts
downstream PUSH ALLOCATION, and `:113–146` holds its private lock for that query,
not for buffers. LSP definition/reference requests were attempted but did not
resolve the closure call completely in this worktree; the runtime diagnosis
does not rely on claiming complete LSP coverage or unmeasured mutex timing.

### Why the idle preview prevents PLAYING

The source path explains the observed sink state without an encoder workaround:

- `cerastream-core/src/preview/leg.rs:191–219` creates the initially closed
  valve and the hardware RGA→caps→encoder branch. Hardware intentionally has no
  separate `preview_convert`; only the software branch creates it.
- `leg.rs:234–239` creates `preview_sink` without disabling its default async
  preroll. Normally this is safe because the idle branch is locked at NULL.
- `leg.rs:309–327` nevertheless requires `preview_convert` when recovering the
  live leg. Its absence makes recovery return `None`.
- `cerastream/src/engine/build.rs:448–453` silently skips installation for that
  `None`. Consequently `engine/preview_leg.rs:190–198` never calls the
  `leg.rs:354–359` deactivation which would lock the subtree at NULL.
- `engine/lifecycle.rs:134–137` waits five seconds but discards both current and
  pending state; `Ok(Async)` is not an error and is therefore accepted. The UI's
  streaming acknowledgement is not proof the pipeline completed PLAYING.

This is the previously deferred `preview_convert` recovery issue plus a
start-success validation gap. It is not a newly discovered need to open the
valve for allocation: the router correctly gets program pools with it closed.
The fix must preserve that independence.

### Independent toggle proof, without modifying the product

A two-second-per-arm board diagnostic uses only stock `fakesrc`, `tee`, queues,
`valve`, `fakesink` and `appsink` — **no router, RGA, MPP or network**. It generates
16 arbitrary 16-byte buffers, not video pixels. Only the closed preview sink's
`async` property changes:

```sh
GST_DEBUG_NO_COLOR=1 GST_DEBUG=basesink:5 timeout 2 gst-launch-1.0 -m \
  fakesrc is-live=true do-timestamp=true num-buffers=16 sizetype=fixed sizemax=16 \
  ! tee name=t \
  t. ! queue ! fakesink name=program sync=false \
  t. ! queue ! valve drop=true ! appsink name=preview sync=false async=true
# Repeat with only the final async=false.
```

With `async=true`, the program waits in preroll, renders **zero** buffers and
the pipeline never posts a PLAYING state change. With `async=false`, the
pipeline posts PAUSED→PLAYING and the program renders **all 16** buffers. Both
commands exit 124 because the closed valve also prevents whole-pipeline EOS;
the exit code is not the oracle. This is a diagnostic toggle, **not a proposed
product workaround or a fix to preview recovery**. The earlier successful
hardware continuity fixture explicitly disabled asynchronous sink preroll, so
it did not exercise this product lifecycle dependency.

### Outcome, scope boundary and restoration

The UI acknowledgement at **11:40:58.322 UTC** was observed for **32.153 seconds**
before the harness requested Stop. H.265 receiver media bitrate remained
**0 bit/s** (explicit receiver measurement at **11:41:02.275 UTC**); link
keepalives at about **0.16 kbit/s** are control traffic, not encoded media.
No usable TS recording or 60-second product pass exists. H.264 was not attempted
after this codec-independent, out-of-scope blocker was identified. No regression
fix/test is claimed: production code is unchanged, and the stock-element A/B
is mechanism evidence only.

Restoration completed at **11:47:01 UTC**: original engine
`2026.9.1+5cfa1ba` and original CeraUI hashes match the preceding restoration;
UI config is byte-identical to its original backup. Both services were active
(engine PID 557179, UI PID 557203), no `srtla_send` remained, debug override was
absent, and the new `opi-stall-restore.timer` was stopped. Temporary board uploads
were removed. Host SRTLA receiver was stopped; the ffmpeg receiver had already
exited and its transient unit was collected. No credentials, frozen elements,
RAUC/OTA state, image pins or release metadata changed; no Rock 5B+ contact.

New evidence, in the same local evidence directory: `stall-board.log` (full
candidate journal plus GST trace), `stall-ui-h265.log`,
`stall-h265-statuses.json`, `stall-receiver.log`, `stall-preroll-ab.log`,
`stall-preroll-ab-observations.md` and `stall-restoration.log`. Next authorized
work would repair hardware-preview recovery/idle gating and require a completed
PLAYING state before reporting start success, then rerun both codec acceptance
tests. This diagnosis does not authorize those excluded repairs.

## Authorized recovery and start-state fixes — 2026-09-06

The owner subsequently authorized both diagnosed repairs, but not transport
changes or the separate SMPTE-switching investigation. The router and frozen
elements are unchanged by this follow-up.

### Fixes and regression lock

`cerastream-core/src/preview/leg.rs::PreviewLeg::from_pipeline` now recovers
the required gated elements without unconditionally requiring `preview_convert`.
If present, the converter is inserted between caps and encoder and remains in
the idle gate. Every adjacent link, beginning at the valve, must match the
recovered chain. Thus the direct caps→encoder hardware shape is accepted, while
a missing converter leaving disconnected software caps/encoder is still refused.
No factory-name or platform exception is introduced. Existing installation now
reaches `deactivate()` and locks the complete idle hardware subtree at NULL.

`cerastream/src/engine/play_state.rs::start`, called by `lifecycle.rs` inside
the existing blocking task, retains the five-second state wait. Acceptance
requires a completed result (`Success` or `NoPreroll`), current `Playing`, and
pending `VoidPending`. `Async`, a different current state or a pending transition
returns the existing typed `EngineError::Internal`, including the bound and
observed states. Existing failed-start teardown, router drainage and transport
rollback handle this error; no new wire error or timeout budget was added.

Seven new tests passed, including failing-first reproductions of both bugs:

| Test | Proof |
|---|---|
| `preview_recovery::hardware_shape_recovers_and_locks_idle_subtree_without_blocking_program` | Real builder hardware shape recovers; all gated elements lock at NULL; parent reaches completed PLAYING and delivers a program sample |
| `preview_recovery::software_shape_keeps_its_converter_in_the_idle_gate` | Existing software converter remains locked at NULL |
| `preview_recovery::missing_required_element_is_not_a_valid_hardware_shape` | A missing required queue is refused |
| `preview_recovery::missing_software_converter_does_not_recover_a_disconnected_branch` | Optional does not mean a broken software chain is valid |
| `play_state::tests::unfinished_async_transition_is_a_bounded_start_failure` | Real unprerolled appsrc→appsink fails the injected 50 ms state wait instead of succeeding |
| `play_state::tests::completed_playing_transition_is_accepted` | Real completed pipeline remains accepted |
| `play_state::tests::genuine_state_transition_failure_is_preserved` | Immediate source/state failure remains an error |

The hardware-shape host test uses codec/converter stand-ins to isolate recovery
topology; it is not hardware encode evidence. The actual board trial below is
separate. The full WebRTC-enabled workspace gate passed **1302 tests / 8 skipped**
in 98.532 seconds, with clean all-targets Clippy, format, doctests and changed-file
LSP diagnostics. The existing ignored SMPTE hardware test was not run or changed.

### Board result: startup fixed, receiver continuity still fails

The cross-built ARM64 candidate SHA-256 was
`99d56a8dffb0c3caed06c63852672414691f35b99614dbe551691ab51886235b`.
It was built against Trixie/GStreamer 1.26.2 with WebRTC enabled and requires at
most GLIBC 2.39 against the board's 2.41 ceiling. Its manual-build stamp remains
`2026.9.1+unknown`; identify this unreleased artifact by hash, not as a release.

The UI configured real HDMI 3840×2160p60000/1001, H.265, maximum 5000 kbit/s,
and clicked Start against the unchanged local SRTLA→ffmpeg receiver setup.
`preview-fix-board.log:3971–4011` records the actual program `pipeline2`
completing PLAYING and returning **`current: PLAYING, pending: VOID_PENDING,
result: SUCCESS`**. The former preroll wait is gone. Unlike the earlier trial,
the receiver now receives real encoded video and audio:

| Measurement | Result |
|---|---|
| Captured TS size | **6,469,832 bytes** |
| Captured media duration | **13.947256 seconds** |
| File-average bitrate (`ffprobe`, TS size / media duration) | **3,711,027 bit/s** |
| HEVC stream | **3840×2160, 60000/1001, 836 packets** |
| AAC stream | **653 packets**, 13.781333 seconds |
| Receiver link snapshots during delivery | **3.080–4.031 Mbit/s** |
| Subsequent measured file-growth window | **0 bytes over 64.109 seconds** |

The file-average bitrate is a real partial-recording measurement, not a
60-second wall-clock throughput claim. Initial receiver logs contain HEVC
`PPS id out of range` warnings; successful metadata/packet counting does not
establish a clean decode or bitstream-quality pass.

The next failure is evidenced but its underlying cause was **not diagnosed or
patched in this task**:

- **12:13:20 UTC:** engine reports `egress link down: send buffer saturating
  (SRTO_SNDDATA) with a stale RTT`.
- **12:13:21:** ffmpeg reports `PES packet size mismatch`, `Packet corrupt`,
  then `Error during demuxing: Input/output error` and exits.
- **12:13:22.932:** `srtla_rec` reports `Failed to read the SRT sock,
  terminating the group`; subsequent reconnect groups cannot use the exited
  receiver. Sender logs later report `no available connections`.
- The engine continues reporting completed PLAYING, but its delivery watchdog
  is withheld and catch-up backlog ages out. State completion is not a promise
  of future transport delivery; this is distinct from the repaired startup lie.

The strengthened browser harness independently samples receiver file size and
rejects a 60-second interval without byte growth. It correctly failed this run;
the file remained fixed at 6,469,832 bytes across all 65 samples. Manual stop
completed before a watchdog kill. Program MPP and the three live producer RGAs
all reported **fallback=0, dropped=0, layout-rejections=0** on teardown. The
preview branch remained idle; this is not a new preview-toggle qualification.

Per the owner's explicit stop-on-new-layer condition, no transport workaround,
receiver replacement or H.264 trial was attempted after this failure. **H.265
does not pass 60 seconds; H.264 remains unrun with these fixes.** The two source
fixes and local regression gate are complete; end-to-end release acceptance is
not. The next investigation must distinguish receiver/harness, SRT transport and
bitstream/mux causes from this new evidence rather than revisiting the router.

### Restoration and retained evidence

At **12:17:08 UTC**, restored original engine `2026.9.1+5cfa1ba`, SHA-256
`05373c94941e7d57106d2f8e61d1292040da9e1ef88cac64ca28fbe42f8a176d`, and
byte-identical original UI config. Original CeraUI executable hash remained
`8385bca5d09c73d8e7ca0c63b5e3a1543dd07e938ff49e9013cb24a5da97f980`.
Services were active (engine PID 604595, UI PID 604610), no sender remained,
diagnostic override was absent, and `opi-preview-fix-restore.timer` was stopped.
Board uploads were removed, host SRTLA receiver stopped, ffmpeg had already
exited, and the temporary cross-build container was stopped. Credentials,
frozen plugins, RAUC/OTA state and image pins were untouched. No release, version
bump, PR or Rock 5B+ contact occurred.

Evidence in the existing local allocation-router evidence directory:
`preview-recovery-red.log`, `preview-fix-nextest.log`, `preview-fix-cross.log`,
`preview-fix-board.log`, `preview-fix-ui-h265.log`,
`preview-fix-h265-receiver-samples.json`, `preview-fix-h265.ts`,
`preview-fix-h265-ffprobe.json`, `preview-fix-h265-ffprobe-errors.log`,
`preview-fix-receiver.log` and `preview-fix-restoration.log`. The start-state
failing-first assertion and passing rerun are also captured in the session
transcript. All durations and rates above distinguish media/file measurements
from wall-clock receiver observations.

## Transport follow-up — both sustained codec trials pass; attribution remains open

The same candidate (`99d56a8dffb0c3caed06c63852672414691f35b99614dbe551691ab51886235b`)
was reused unchanged. No product code, sender configuration, buffer limits, FEC
policy or latency was patched to obtain these results.

### Harness hypothesis tested first

Host ffmpeg resolved `libsrt.so.1.5` to an **unowned local installation** at
`/usr/local/lib/libsrt.so.1.5.5`, runtime-reported version 1.5.5, SHA-256
`fe721ab0688dc3fbacf035071f958553c337a5f0664062f0ad9572fb455752d2`.
The packaged alternative was `/usr/lib/libsrt.so.1.5.6`, runtime-reported 1.5.6,
owned by host package `srt 1.5.7-1.1`, SHA-256
`e4ae95d61cba092db4ea097462a77d53b1ecf2b53258b684c5248b16891ee889`.
The package version and runtime string are distinct facts, not interchangeable.

The first discriminating change was **only** per-receiver-process
`LD_LIBRARY_PATH=/usr/lib`. The same ffmpeg command, SRTLA receiver binary,
UDP ports, board binary and actual UI start path remained in use. No global
loader configuration or library installation was changed. A retained
`receiver-system.sh` wrapper makes the packaged-library resolution explicit and
checks it before starting ffmpeg; this removes hidden runtime selection from
future trials but is **not a proven fix for the earlier cutoff**.

CeraUI source inspection identified `srt_latency` in milliseconds (schema default
2000), start assembly in `modules/streaming/cerastream-backend.ts`, and sender
launch in `modules/streaming/streamloop/start-stream.ts`. Normal start does not
request FEC from cerastream merely because legacy FEC/recovery settings persist.
Sender process stdout is inherited; stderr is handled by the process runner's
logging/error path. Accordingly, the captured `ceralive.service` journal includes
the sender's own `no available connections` messages, not just engine errors.
The trial receiver's `latency=1500000` is **microseconds**, i.e. 1500 ms, not
1,500,000 ms. This value was unchanged between failed and successful trials;
the separate board script's 200000 µs setting is not the harness used here.
No buffer/FEC or unit-conversion mismatch was established as the cutoff cause.

Initial LAN inspection: board route uses Ethernet `eth1`; host route uses
`wlan0`. Host WLAN counters reported zero errors/drops, and 20 pings returned
20 replies, zero loss, average 1.105 ms. There were no retained kernel or
NetworkManager/iwd/networkd events in the original 12:12:50–12:13:35 UTC failure
window. These observations do not exclude transient packet loss during that
earlier run; the later sustained media trials prove only their own windows.

### Actual uninterrupted receiver results

Both trials used real UI Start/Stop, HDMI 3840×2160 at 60000/1001, and the same
maximum 5000 kbit/s configuration. The existing browser harness sampled output
file size every second and rejected any five-second no-growth interval. Rates
below are byte deltas over measured **wall-clock** windows, not configured targets.

| Codec | Measured window | Bytes delivered in window | Mean receiver bitrate | Continuity |
|---|---:|---:|---:|---|
| H.265 | **64.118 s** | **29,360,128** | **3,663,262 bit/s** | No five-second growth stall |
| H.264 | **64.100 s** | **29,884,416** | **3,729,724 bit/s** | No five-second growth stall |

Each complete recording spans **80.580489 seconds** and contains **4830 video
packets** plus **3776 AAC packets**. H.265 TS size is 36,843,488 bytes
(file-average 3,657,807 bit/s); H.264 is 38,087,484 bytes (file-average
3,781,310 bit/s). These file/media-time rates are separate from the table's
wall-clock measurements. ffmpeg's EOF/I/O messages at the intentional UI Stop
occur after the completed measurement windows and are not mid-stream failures.
This establishes the two bounded sustained-media gates; it is not a blanket
decoder, failover, reconnection or prolonged reliability certification.

### Negative control prevents a false root-cause claim

The receiver was then deliberately returned to
`LD_LIBRARY_PATH=/usr/local/lib`, with the old runtime. That short H.265 control
also delivered **37.821100 seconds**, 19,071,284 bytes and 2267 video packets,
without reproducing the earlier 14-second cutoff before intentional Stop.

Therefore the evidence does **not** prove that the old library caused the
cutoff. A deterministic 14-second buffer/timeout explanation is not supported
either. The original ordering remains known — send-buffer saturation/stale RTT,
receiver demux I/O failure, SRTLA group termination — but which component or
transient event initiated it is unresolved. Classification remains **unattributed
intermittent failure**, neither a confirmed product bug nor a confirmed harness
artifact. No speculative transport patch or product regression test was added.

Both requested 60-second codec trials pass, but **the root-cause objective is
still open**. A future recurrence needs simultaneous sender/receiver SRT statistics
and packet capture around the onset; passing runs alone cannot settle attribution.

### Restoration and evidence

Restored **12:43:35 UTC**: original engine `2026.9.1+5cfa1ba` and original CeraUI
hashes matched, original UI config compared byte-identically, both services were
active (engine 646352, UI 646375), and no sender remained. The debug override and
board uploads were removed, `opi-transport-restore.timer` stopped, and task-owned
host receiver resources stopped/exited. Existing host receiver services on ports
4000/4001/5000 were not touched. Credentials, global host loader configuration,
RAUC/OTA, image pins, frozen elements and release metadata were unchanged. No
Rock 5B+ contact occurred.

Retained evidence in the same repo-local directory: `transport-system-h265.log`,
`transport-system-h264.log`, their `-receiver-samples.json`, `.ts` and
`-ffprobe.json` files, `transport-old-negative-h265` artifacts,
`transport-receiver-journal.log`, `transport-board.log`,
`transport-restoration.log`, and `receiver-system.sh`. No production rebuild or
full-suite rerun was needed: the previously tested 1302-pass candidate was unchanged.

### Release disposition — owner authorization

The owner accepted the unreproduced cutoff as a flagged, non-blocking observation
and authorized committing this investigation and preparing the next stable
engine release. Transient receiver-side network noise is a possibility, **not a
proven root cause**. No further transport investigation or patch is included.
The two sustained codec runs are the bounded capability evidence; separate
SMPTE/failover, replug and longer-soak limitations are not promoted by this decision.

`2026.9.2` was prepared in the Cargo workspace at this point: `v2026.9.1` already identifies the
older `5cfa1ba8` source and must not be reused or moved. Publication is through
`publish-release.yml` on merged canonical `main`, with `release_type=stable` and
`publish=true` (the workflow has no `dry_run` input). Engine release `v2026.9.2`
was published 2026-09-06; this note makes no image re-pin claim.
## Separate synthetic-switch timing follow-up

The SMPTE selection failure recorded below has a board-independent reproduction
and a local production-builder fix, documented in
[synthetic fallback timing](synthetic-fallback-timing.md). It is a raw-buffer
timestamp/output-floor failure, not a change to ALLOCATION routing. Hardware
confirmation remains outstanding; historical board results below are preserved.
