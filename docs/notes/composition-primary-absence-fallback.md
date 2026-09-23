# Composition has no primary-absent operating mode [RESOLVED 2026-09-23 — host-verified, board row owed]

**Status:** RESOLVED by the capture-failover-resilience effort, 2026-09-23. The
gap this note recorded on 2026-09-19 is implemented as a black floor behind the
compositor's primary pad plus a timed suspend to secondary-only streaming and a
resume to PiP; the contract is
[`capture-leg-resilience.md` §11](capture-leg-resilience.md#11-internal-transitions-and-suspensions).
The resolution is host-verified against a stand-in compositor; the physical HDMI
pull on a real `rgacompositor` session is still owed (todo 17's R-F row) and no
board has run the fix. The analysis below is kept verbatim as the record of WHY
the gap existed and what the design had to answer; the table is corrected to the
merged state of the two adjacent fixes.

## The one-line version

While a composition session's primary input is absent, the session produces
**zero output**. Not degraded output, not secondary-only output: nothing.
`rgacompositor` refuses every frame it cannot build on a primary, and the
secondary is an overlay with no program path of its own. The absence lasts
exactly as long as the operator's cable work does, so a realistic HDMI camera
swap is a realistic outage of the recording and the stream.

## What exists today, and what is in flight

Three pieces are needed for a composition to survive an operator-paced HDMI
swap. Two are fixes to the recovery machinery; the third is this note's
subject. Read their scopes carefully, because each one is easy to mistake for
the others.

| Piece | What it does | Where it stands (updated 2026-09-23) |
|---|---|---|
| **Fault attribution + primary tracking** | A compositor refusal and a primary-leg error become ONE `CompositionFault`. The primary is degraded (so the existing rejoin loop owns recovery), the fault is latched for the episode so the untouched secondary is no longer torn out and blamed, and `Session::resume_composition` rebuilds the secondary when the primary rejoins. | [PR #182](https://github.com/CERALIVE/cerastream/pull/182), **merged** as `21f6173`. Host-verified by nine tests; one real short disconnect observed on hardware (below). The long-pull case remains untested on a board. |
| **Source-change wake-up** | Once the five-attempt rebind budget is spent, recovery is supposed to go dormant until the receiver relocks and the kernel raises `V4L2_EVENT_SOURCE_CHANGE`, which resets the budget. That watch used to die on its first tick: `SourceChanges::take_changed` (`engine/capture/hdmirx/node.rs`) treated only `WouldBlock` as "no event pending", while the kernel's empty-queue answer to a non-blocking `VIDIOC_DQEVENT` is `ENOENT`. The watch was retired immediately (`HDMI source-change watch retired: device=/dev/video0 error=No such file or directory`), on every session, on the released `2026.9.5`. | **Merged** as `e0f0914` ([PR #183](https://github.com/CERALIVE/cerastream/pull/183)). `ENOENT` is accepted alongside `WouldBlock`; host-verified against a stubbed ioctl layer, no board ran it. The five-probe budget it reset is itself now only the fast lane of [`capture-leg-resilience.md` §10](capture-leg-resilience.md#10-recovery-lanes). |
| **Secondary-only fallback during primary absence** | Keep producing single-source output from the secondary while the primary is gone; re-compose to PiP when it returns. | **Implemented** as the floor + suspend mechanism of [`capture-leg-resilience.md` §11](capture-leg-resilience.md#11-internal-transitions-and-suspensions): an in-graph black floor (`composition/build.rs::composition_floor_black_leg_spec`) keeps the compositor fed the instant the primary is lost, `composition_suspend.rs` requests an internal transition to a secondary-only switching session after `COMPOSITION_SUSPEND_GRACE_MS` (2 s), and a stable primary return requests the resume to PiP. Host-verified with a `fallbackswitch` stand-in for `rgacompositor` (not installed on the host); the physical R-F drill is owed. |

With all three landed, a camera swap of any duration is meant to show a black
primary with the PiP overlay for two seconds and then the secondary full-frame,
snapping back to PiP once the new camera is stable. The output during the
absence is no longer zero. That is the host-verified design; whether the real
`rgacompositor` behaves with the floor in front of it is the board question the
R-F row exists to answer.

Timing, for scale. The rejoin loop runs on the engine tick
(`CERASTREAM_RUN_TICK_MS`, default 200 ms), a failed probe is bounded by
`REBIND_PROBE_TIMEOUT` (500 ms), and `REBIND_ATTEMPT_BUDGET` is 5, so the fast
burst is spent within roughly one to three and a half seconds of cable-out
time. An operator walking to a rack, unseating one camera and seating another
takes longer than that. The wake-up fix makes the eventual recovery
independent of that number; nothing makes the gap itself shorter than the
swap.

## Why the output is zero, structurally

`rgacompositor` is an aggregator with an asymmetric contract: `sink_0` is the
NV12 accumulator the output frame is built on and is mandatory; `sink_1` is a
BGRA overlay blended onto it and is optional. When `sink_0` has no frame the
element does not emit the overlay alone, and it does not emit the last good
frame either. It posts `GST_ELEMENT_ERROR` and returns
`GST_FLOW_NOT_NEGOTIATED` from `aggregate()`
(`gstreamer-rockchip/gst/rockchiprga/gstrgacompositor.c:639-649`, `:729-736`).
`gst_aggregator_aggregate_func` then sets every sink pad flushing
(`gstaggregator.c:1540-1551`), so the secondary's own chain function returns
the same flow error upstream and its source task stops.

So there is no "primary-absent, secondary-only" state in the graph. The
compositor's src pad simply produces nothing until a primary frame exists
again. The engine has two states for a composition, healthy and down, and
nothing in between.

## The evidence trail

**The original defect, 2026-09-19, Orange Pi 5 Plus, released `cerastream 2026.9.5`.**
Physical HDMI unplug during a live HDMI + BRIO composition, 2/2 runs. Six to
seven error events inside 0.13 s, led by

```
no 2D compositor available for rgacompositor: sink_0 has no primary frame
```

followed by `pipeline_playing: false` and `frames_emitted` frozen
byte-identically on every later status tick. Reconnecting the cable recovered
nothing. That is the misattribution and the untracked-primary defects PR #182
addresses; it is recorded here only as the baseline.

**The 09:41:39 event, 2026-09-19, same board, PR #182 candidate
(`cerastream 2026.9.5+68c4826`, PR HEAD `68c4826f`).** During an operator
short-pull attempt the kernel and the engine both registered a real fault at
`09:41:39`: a `/dev/video0` v4l2 poll error, the identical compositor refusal
above, and the forced cascade onto `/dev/video1`. The PR #182 notice fired
with the correct subject:

```
capture input '/dev/video0' unavailable (composition primary lost: Could not read from resource.); streaming continues on remaining inputs
```

The fault was attributed to the primary, not the BRIO. One immediate rejoin
attempt (t+0.012 s) failed `no_signal`, and from t+2.051 s onward
`pipeline_playing` read `true` with `frames_emitted` climbing. That is the
attribution half of PR #182 confirmed on hardware for a brief disconnect.

Two things that same event does NOT show, and must not be read as showing:

- It does not show the secondary streaming on its own during the absence. The
  compositor refusal is the same element error as the baseline, on the fixed
  binary. The output resumed because the primary came back quickly enough for
  the rejoin loop to catch it inside the budget, not because anything produced
  frames while it was gone.
- It does not exercise the long pull. No disconnect longer than the rebind
  budget has been run against the candidate. The prediction from code reading
  is that such a pull leaves the primary degraded until the wake-up fix lands;
  the prediction is unverified in either direction.

## A misleading message, recorded rather than fixed

`capture_degraded_notice` (`engine/capture_resilience.rs`) renders every
degraded input as

```
capture input '<id>' unavailable (<why>); streaming continues on remaining inputs
```

and PR #182's `CompositionFault` reuses it. For a non-composition session the
sentence is true: legs are spliced onto `fallbackswitch`, and losing one input
leaves the others producing program output. For a composition session whose
PRIMARY is the lost input it is aspirational. The remaining input is an
overlay whose pad the aggregator has just set flushing; nothing continues.

This is a documentation-accuracy issue in the operator-facing text, minor and
specific to composition mode. It is noted here so nobody reads the notice as
proof the secondary is carrying the stream. Changing the wording is a wire
surface decision (CeraUI renders the string) and is not part of any of the
three pieces above.

## The proposed direction

When the composition primary is degraded, fall back to **secondary-only
single-source streaming**: bypass the compositor, or hold it in a
passthrough-equivalent configuration where the secondary feeds the encoder
directly, so the stream and any recording continue with the secondary camera
full-frame. When the primary rejoins, re-compose to the configured PiP layout.
The return half already exists in `resume_composition`, which is why this is
recorded as an extension of PR #182's recovery rather than a competing design.

The intended operator experience is that a camera swap shows the second camera
for the duration and snaps back to PiP when the new camera locks. No manual
stop, no black frames, no frozen status.

## Why this is real work and not a follow-up patch

- **A third session state.** Composition today is healthy or down. Secondary-only
  is neither, and it has to be observable: status, health, the degraded-input
  notice and CeraUI's rendering all need to agree that the session is live on
  one input and will re-compose. The latch introduced by PR #182 tracks an
  episode; this state has to persist across it.
- **The compositor's src pad.** Either the compositor is unlinked and relinked
  around the encoder while the pipeline is PLAYING, or the secondary is routed to
  `sink_0` as a temporary primary with the geometry and format contract that
  implies (the secondary normalizes to BGRA for `sink_1`; `sink_0` expects NV12).
  Both are live graph surgery on a running encoder with a DMA-BUF pool, the same
  class of change `composition-lifecycle.md` had to make transactional with
  rollback.
- **Interaction with `fallbackswitch`.** Non-composition sessions already have a
  single-source fallback machinery and a switch engine for source changes
  (PR #178, #179). A composition session deliberately uses a different graph.
  Secondary-only fallback either reuses that machinery, which means a
  composition session has to be able to host a switch, or duplicates its
  semantics, which is the kind of second copy this repo's notes exist to
  prevent. Neither answer is obvious and the choice affects the wire contract.
- **Frame cadence and encoder continuity.** The secondary is typically a UVC
  camera at a different resolution and rate from the HDMI primary. Encoder caps
  are negotiated once; keeping the encoder running across the switch means
  scaling and rate-adapting the secondary to the primary's contract, or
  accepting a renegotiation the receiver and recording have to survive.

None of that is a bug fix. It is a new operating mode for the RK3588
composition graph, with its own tests, its own hardware receipt and probably
its own schema field.

## Cross-references

- PR #182, fault attribution and primary tracking:
  <https://github.com/CERALIVE/cerastream/pull/182>, merged as `21f6173`. Its
  documentation adds an AGENTS.md section and `capture-leg-resilience.md` §8
  that this note does not restate.
- The `ENOENT`/`WouldBlock` wake-up fix is PR #183
  (<https://github.com/CERALIVE/cerastream/pull/183>), merged as `e0f0914`. Its
  scope is `engine/capture/hdmirx/node.rs::take_changed` and nothing in this
  note.
- The resolution itself: `capture-leg-resilience.md` §11 and the AGENTS.md
  section "CAPTURE LOSS NEVER STOPS THE PICTURE".
- [`composition-lifecycle.md`](composition-lifecycle.md) for the transactional
  teardown/rebuild pattern any live graph change here would follow.
- [`capture-leg-resilience.md`](capture-leg-resilience.md) for the degrade and
  rejoin policy the fallback would extend, and its explicit "no new mixer
  features" non-goal, which this work would consciously revisit.
- The composition mode contract itself: AGENTS.md, "RK3588 COMPOSITION IS A
  DISTINCT SESSION MODE".

## Not claimed

The 2026-09-19 text above was written with no code changes and no board
touched. The 09:41:39 event is one short disconnect on one board; it is not a
qualification of PR #182's long-pull case, which still owes an operator-paced
pull. The 2026-09-23 resolution is host-verified only: the floor's `rgaconvert`
leg has never been realized (the host has no RGA plugins), no real
`rgacompositor` has been fed by the floor, and no physical HDMI pull has crossed
the floor into a suspend and back. Those are todo 17's R-F row, owed, with the
plan's own floor decision rule (revert the floor commit alone if R-F fails or
cannot run) left to that drill.
