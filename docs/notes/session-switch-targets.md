# Live switch targets and synthetic colour [PARTIAL]

The engine-side U6 prerequisite is implemented. Engine **2026.9.3** and bindings
**2026.9.6** are the release pair for
[`schema 0.18.0`](../adr/schema.md#0180--current-session-switch-targets).
Consumer integration and the ten UI-driven board cycles are not claimed.
For new wire changes, merge the producer first, then sync CeraUI's `packages/cerastream` fixtures.

## Session authority

`engine/session_switch.rs` projects the live `Session.legs`, not the registry or
HAL catalog. Query, status and manual-switch admission share the linked-pad and
switch-state predicate. The roster contains `{input_id, kind}` with `kind` equal
to `capture`, `synthetic` or `network`. Synthetic ids are the built `a` (ball) and
`b` (SMPTE) legs, not the idle `test` pipeline id. Labels are consumer presentation;
capture identity/naming still comes from `list-devices`.

The test pictures `a` and `b` are offered while they do not run. Picking one starts it, and
the program moves once it delivers: see
[on-demand test pictures](synthetic-fallback-timing.md#on-demand-test-pictures-exists-host-tests-only).

Passthrough and composition return no targets because neither has a program
`fallbackswitch`. A disconnected pad is excluded even before its leg record is
removed. Recovery becomes visible only after the existing rebind commits the new
leg. Querying never probes, realizes or invents a leg. Snapshot freshness does not
reserve a target or fence a future session; callers still handle switch refusal.

Same-ID capture recovery completes `Lost → Probing → Standby` under the commit
lock before the leg is recorded recovered or promoted. The earlier implementation
stopped at `Probing` yet changed the actual active pad, excluding the active capture
from its own roster. Recovery now checks the transition result before committing
the leg; refusal discards the attempted leg without clearing degradation or
announcing success. Automatic selection checks pad existence and FSM acceptance
before changing the pad or reported active input. The roster gate is unchanged.

The consumer-facing names `switch_targets` and `list-switch-targets` are retained.
The complete item shape is deliberately small and stated above; an inherited
consumer expecting other fields must reconcile against these published types,
not redeclare its own wire interface. No consumer checkout was used to validate
this producer candidate.

## Source-mode fields and the standby leg (schema 0.21.0, 2026-09-23)

Two additions from the capture-failover-resilience effort, both additive and
both host-verified only:

**`source_width`, `source_height`, `source_framerate`.** The roster reports the
capture leg's negotiated source caps before decode, scaling and retiming, not the
encoder mode or the device's advertised ladder. All three fields are omitted
until fixed caps provide positive dimensions and frame rate. Synthetic and
network targets omit them as before. Absence means unknown, never native: a
0.20.0 binding strips the fields and keeps the roster. Reading the source pad's
current caps does not open the device or renegotiate the graph.
`active_encode.capture.active_source` reports the same negotiated size and rate. The
capture plan's `Leg.source_mode` verdict still feeds failover ranking and that block's
`retimed` and `rescaled`; it is not evidence for a roster label. See
[`capture-leg-resilience.md` §12](capture-leg-resilience.md#12-backup-source-modes-and-retime-reporting).

**The standby leg is never a target.** A transcode switching session now always
builds a passive black `standby` leg (`STANDBY_LEG_ID`) beside `a` and `b`. It
is linked and pre-rolled like any other leg and the engine switches to it when
the last real camera is lost, but it is excluded from the roster before any pad
or FSM check (`session_switch.rs::switchable_leg`), a `switch-input` naming it
answers the same refusal as an unknown id, and the failover ranking never
selects it while a real camera remains. The session roster predicate is
otherwise unchanged. A standby session reports `capture.state = standby` with no
`active_source`; the roster still lists the real legs that may be switched to.
See [`capture-leg-resilience.md` §9](capture-leg-resilience.md#9-standby--the-last-camera-never-stops-the-picture).

Regression: `engine/tests/capture_failover.rs` pins the standby leg's exclusion
from targets and admission, and the roster's source fields for a retimed backup;
`engine/tests/session_switch.rs`'s colorimetry enumeration gained the
`("standby", Some("bt709"))` tuple because standby is a real, always-built leg.
No board has run either.

### Negotiated camera formats [PARTIAL, host tests only]

Read the engine journal for `negotiated-format`. For example:

```text
negotiated-format graph=cerastreamprogram0 open=2 node=/dev/video7 codec=mjpeg size=1920x1080 rate=60000/1001
```

Match the node to the live camera roster, not a serial. Within one process,
`graph` is the pipeline name and `open` identifies the attached source leg.
A new attachment gets a new number. Both selected and spare cameras report
fixed source caps before decoding and scaling, on negotiation or a format
change. A cut or encoder-only edit need not produce another line. Missing
or incomplete caps are not evidence of a mode. Negotiation alone does not
prove a camera kept delivering pictures or a graph went on air.

## Discriminating synthetic caps

The production session builder gives its two synthetic legs identical output
geometry/format/rate but different explicit colorimetry:

| Leg | Pattern | GStreamer colorimetry | Meaning |
|---|---|---|---|
| `a` | ball | `bt709` (`2:3:5:1`) | limited range, BT.709 matrix/transfer/primaries |
| `b` | SMPTE | `2:4:7:1` | limited range, BT.601 matrix, sRGB transfer, BT.709 primaries |

The caps are set before each leg is built; no camera metadata is overridden, no
global output colour is forced, and no untagged/default vector is substituted.
The production raw-frame test runs A→B→A through the engine actuator into the same
x264 encoder sink, observing five frames with each expected caps value. This
proves synthetic generation/negotiation and per-active-leg raw metadata without
a camera. It does **not** establish 4K60 throughput, CSC pixel accuracy, Rockchip
codec reset behavior, or muxed VUI.

## Muxed VUI verdict: blocked on Rockchip transfer 7 (todo 33)

Source inspection of CERALIVE/gstreamer-rockchip `gst/rockchipmpp/gstmppenc.c`,
`gst_mpp_enc_apply_colorimetry`, shows transfer cases for BT601, BT709,
BT2020_10 and BT2020_12 only (lines 687–703 in the inspected checkout). The default
logs `unsupported color transfer %d; omitting VUI` and returns success **before**
the `prep:colorspace`, `prep:colorprim`, `prep:colortrc`, and `prep:range` writes
(lines 719–722). `gst_mpp_enc_set_format` invokes this mapping for explicitly
tagged caps (lines 1606–1621). sRGB is transfer 7 in the GStreamer tuple, not a
V4L2 transfer enum value; those numeric namespaces must not be conflated.

Therefore B **can carry `2:4:7:1` to the raw encoder boundary**, but that vector
cannot be asserted on the Rockchip muxed output with the inspected mapping.
Depending on prior configuration it can omit or retain old metadata; neither is
the required active-leg VUI. No firmware/bitstream result was measured here and
the previously recorded 4,786 untagged frames are historical evidence, not a new
run. A plugin fix and real encoded-output validation belong to todo 33. No plugin
file was changed and no board commands were run.

Two synthetic legs remove the camera requirement for exercising the colour
transition, **not** the transfer-7 blocker. U6 remains BLOCKED at 0/10 cycles:
publication → consumer integration → plugin prerequisite → actual CeraUI-selector
cycles, at least 30 seconds per leg, with receiver continuity, unchanged restart
count/graph identity and active-leg VUI all measured.

## Regression evidence

- Before implementation, five engine roster tests failed with JSON-RPC
  `method_not_found`; two Zod tests failed because `switch_targets` was stripped.
- Before explicit synthetic caps, the production-builder test observed
  `[(a, None), (b, None)]` rather than the required two colour strings.
- The focused engine suite then passed all eight tests, including those negatives,
  stale target refusal and the live A→B→A encoder-boundary test. The binding
  roster suite passed all three tests.
- The full-duration lifecycle e2e uses the real binary/UDS/SRT path and now checks
  idle/live/stopped rosters, refusal of idle id `test`, and session identity across
  switching. It is a host regression, never a substitute for the UI board drill.

### Final implementation gate (2026-09-14)

| Gate | Result |
|---|---|
| `cargo fmt --all -- --check` | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass |
| `cargo test --workspace` (full-duration soak) | **1,331 passed / 0 failed / 8 ignored**, exit 0 |
| Binding `bun test` | **172 passed / 0 failed**, including Rust-server client tests |
| Binding lint, typecheck, build | pass |
| Production unwrap audit | pass |

The supplied Rust baseline was 1,323 passed / 8 ignored; all eight new regressions
run and the ignored count is unchanged. Rust LSP checks returned no errors;
TypeScript LSP was unavailable (installation previously declined), so its successful
Biome and compiler commands are the diagnostic evidence instead.

Earlier attempts are not counted as passes: an interrupted detached launch had no
exit result; the first completed run hit Clippy size/complexity ceilings and a
Unix-socket path-length error caused by the chosen temporary directory; the next
run caught the stale `hello` schema-version snapshot. The final run uses a short,
unique temporary directory, the original test bounds, and a snapshot regenerated
through `UPDATE_FIXTURES=1`. No existing assertion was removed or weakened.

### Same-ID recovery correction (2026-09-14)

Four added hardware-free regressions failed against the reviewed implementation:
both active and standby recovery observed `Some(Probing)` with
`DeviceNotFound("usb")`; automatic selection moved the reported active input
despite FSM refusal; a rejected recovery transition still cleared degradation.
After the correction all **37 capture-resilience tests pass**, with no ignores.
The recovery cases check the query, serialized status roster, active selection,
FSM state and actual manual-switch admission/pad selection.

Final correction gate (full-duration, completed 2026-09-14):

| Gate | Result |
|---|---|
| `cargo test --workspace` | **1,335 passed / 0 failed / 8 ignored**; 70 summaries, cross-checked against individual rows |
| Full-duration SRT e2e | **61.99 s**, pass |
| Binding `bun test` | **172 passed / 0 failed**, **638 assertions**, 12 files |
| Format, workspace all-target Clippy `-D warnings`, production unwrap audit | exit 0 |
| IPC echo-server build, frozen binding install, binding lint/typecheck/build | exit 0 |
| Changed Rust files, LSP error diagnostics | none |

This is four additional passing tests against the reviewed 1,331-test baseline,
with all eight existing ignores unchanged. Earlier attempts are not counted: the
first caught an unused production helper after changing the automatic pad lookup;
the next used a delayed detached launch and was terminated by the terminal harness
during e2e, with no workspace exit result. The final direct-detached run completed every
gate, with the full soak duration and no assertion changes. Runtime: Cargo 1.97.1,
Bun 1.4.2; the inherited package-manager pin was not edited.

The separate plugin candidate `fix/srgb-transfer-vui` at `7e2e5f5` reportedly maps
GStreamer sRGB transfer **7** to H.26x transfer **13**, with independently parsed
real MPP SPS output showing transfer 13 / matrix 6. This is supplied sibling-lane
evidence, not a new measurement here, and does not replace the muxed-output/UI
board gate above. The original blocker record and `2:4:7:1` vector are retained;
U6 remains **0/10**, with publication and consumer integration still pending.
