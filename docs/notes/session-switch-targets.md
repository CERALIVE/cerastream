# Live switch targets and synthetic colour [PARTIAL]

The engine-side U6 prerequisite is implemented. Engine **2026.9.3** and bindings
**2026.9.6** are the release pair for
[`schema 0.18.0`](../adr/schema.md#0180--current-session-switch-targets).
The later accepted U6 receipt records consumer integration and ten UI-driven OPi
cycles; see [the bounded result below](#accepted-u6-board-receipt). The historical
blocked records remain dated evidence, not current U6 status. Item 33 adds the
host-tested U7 caps repair without changing this published wire contract.

## Session authority

`engine/session_switch.rs` projects the live `Session.legs`, not the registry or
HAL catalog. Query, status and manual-switch admission share the linked-pad and
switch-state predicate. The roster contains `{input_id, kind}` with `kind` equal
to `capture`, `synthetic` or `network`. Synthetic ids are the built `a` (ball) and
`b` (SMPTE) legs, not the idle `test` pipeline id. Labels are consumer presentation;
capture identity/naming still comes from `list-devices`.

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

## Discriminating synthetic caps

The production session builder gives its two synthetic legs identical output
geometry/format/rate but different explicit colorimetry:

| Leg | Pattern | GStreamer colorimetry | Meaning |
|---|---|---|---|
| `a` | ball | `bt709` (`2:3:5:1`) | limited range, BT.709 matrix/transfer/primaries |
| `b` | SMPTE | `2:4:7:1` | limited range, BT.601 matrix, sRGB transfer, BT.709 primaries |

The caps are set before each leg is built; no camera metadata is overridden, no
global output colour is forced, and no untagged/default vector is substituted.
`encode::leg_output_caps` now accepts an optional resolved GStreamer colour string and
carries the resolved value alongside geometry/format/rate. The synthetic builder
uses that common helper instead of enriching caps afterward. A non-HDMI leg
therefore need not repair missing colour itself. Unknown capture/network colour
passes `None` and remains unspecified for source negotiation; HDMI's own current
source resolver is unchanged. No shared BT.709 default or forced cross-leg CSC
is introduced.

This fixes **U7**, the latent common-helper asymmetry. It does **not** explain U5:
HDMI already returned directly from its self-enriching builder. Failing-first
tests send BT.709, the authorized `2:4:7:1` discriminator and its full-range
counterpart through a non-HDMI Camlink graph on software and RGA normalization.
They assert terminal colour, dimensions and fractional rate; a separate test
keeps unknown colour unknown at SD and 4K sizes. These are host graph tests,
not a hardware converter/pixel-accuracy qualification.

The production raw-frame test runs A→B→A through the engine actuator into the same
x264 encoder sink, observing five frames with each expected caps value. This
proves synthetic generation/negotiation and per-active-leg raw metadata without
a camera. It does **not** establish 4K60 throughput, CSC pixel accuracy, Rockchip
codec reset behavior, or muxed VUI.

## Historical prerequisite: Rockchip transfer 7 (before plugin .4)

The following was the producer implementation's original blocked verdict,
superseded by the accepted U6 receipt below. It is not the U7 helper defect.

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

At that correction's close, the separate plugin candidate `fix/srgb-transfer-vui` at `7e2e5f5` reportedly mapped
GStreamer sRGB transfer **7** to H.26x transfer **13**, with independently parsed
real MPP SPS output showing transfer 13 / matrix 6. This is supplied sibling-lane
evidence, not a new measurement here, and does not replace the muxed-output/UI
board gate above. The original blocker record and `2:4:7:1` vector are retained;
U6 remains **0/10**, with publication and consumer integration still pending.

## Accepted U6 board receipt

The retained `u6-TEN-CYCLE-RESULT.md` supersedes the prerequisite's 0/10 status:
**10/10 OPi cycles PASS**, each leg dwelled at least 32 seconds, through the real
CeraUI source selector. Engine 2026.9.3 and plugin `.4` were installed. This is
accepted prior evidence, not a board run of item 33's new U7 code.

The owner-authorized vector is **real HDMI BT.709 (`2:3:5:1`) ↔ synthetic
SMPTE-B `2:4:7:1`**, not the original literal HDMI-sYCC601 ↔ untagged-SMPTE
vector. No available camera could supply that original discriminator: Sony has
no documented selector; the Osmo measured the same `2:3:5:1` as HDMI and its
MJPEG path produced zero frames. The authorized vector preserves different
transfer/matrix values; this repair must not normalize both legs to BT.709 or
silently demand the unavailable camera setting.

Each cycle recorded `negotiation_failed=0` and unchanged `encoder-restarts`.
Independent inspection found 375 muxed SPS records forming 21 colour runs:
B primaries/transfer/matrix **1/13/6 TV** → HDMI **1/1/1 TV** on every return.
This is muxed VUI evidence, stronger than admission or raw-cap observation.
Recording SHA-256:
`00edc61202149beae0f22ed808cabcdd5433375f236afa89450b55ce9ee3db33`.

The whole recording is **not clean**: one post-cycle-10 truncated EOF PES
(7,544/7,921 bytes, starting 1,101,848 bytes after the first post-cycle byte
observation), twenty equal-PTS boundary pairs, and 239 ffprobe warning lines
remain open. Zero TS continuity errors and no backwards PTS do not turn those
into unique-PTS or clean-decoder claims. The separate recurring ~90-second
provision-service stop timeout also remains open. See the
[qualification note](4k60-qualification.md#carried-findings--still-open) for
their relationship to the separately decoded throughput recordings.
