<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## THE ENCODER RESTART COUNTERS ARE READ NOW (2026-09-19) [EXISTS — host-verified, NO board has run it]

The Rockchip MPP encoder recovers from a runtime fault by destroying and
recreating its MPP context (bounded: three restarts per ten seconds, then
`GST_STREAM_ERROR_ENCODE` / `encoder restart budget exhausted`), and has
published a read-only `encoder-restarts` counter for it all along; PR #44 added
`kernel-faults` beside it for the kernel-attributed subset. **cerastream read
neither** — a tree-wide grep for `encoder-restarts` returned zero matches.

So a real RKVENC hardware fault on a shipped board was recovered from and left
**no trace anywhere in the product**: the counter advanced inside the element, the
stream carried on, and nothing logged it, reported it, or made it answerable
afterwards. A mechanism that CAN recover from a fault is not a product that KNOWS
one happened. The 2026-09-19 Rock drill had to read `encoder-restarts` from a
purpose-built harness pipeline of the engine's own shape for exactly this reason.

`engine/encoder_health.rs` is the watch, seeded per session at build from the
realized element and polled by `Engine::liveness_status_tick`. Five things about
it are decisions rather than detail.

- **It is a POLL because it has to be.** Neither property emits
  `g_object_notify` — confirmed on a live element, where `-v` prints nothing as
  the value changes — so a signal subscription would be wired to an edge that is
  never raised.
- **It rides the EXISTING 2 s liveness heartbeat, not a second loop.**
  `liveness_status_tick` already runs on the supervision loop and already builds
  the `active_encode` block these counters ride on, so they are read exactly when
  the status carrying them is built and a heartbeat can never publish a value
  older than its own tick. The read sits under `inner` next to
  `active_encode()`'s existing `pipeline.current_state()` — a property read, NOT
  the bounded GStreamer probe the mutex anti-pattern keeps out — and the warning
  is emitted after the lock is released, the same shape the publish already had.
- **Only an INCREASE is news.** The absolute value starts at `0` and means
  nothing alone: a reader that alerted on "non-zero" would be silent for the one
  sample that matters and then shout forever after. The comparison is against
  this element's own previous sample, a backwards-moving counter is not a
  restart, and the baseline is taken AT SESSION BUILD so a restart in the
  PLAYING-to-first-heartbeat window still reads as a rise.
- **Absence is an answer, never a zero.** A passthrough session has no encoder, a
  software encoder has no such property, and a plugin predating either counter
  exposes none — all three report the wire field ABSENT, while `Some(0)` is the
  positive claim "asked, and has not restarted". Because `property::<u64>` PANICS
  on a missing name or a type mismatch and the element ships in a separately
  versioned package, the probe checks name + `G_TYPE_UINT64` + READABLE first and
  degrades to "not watched" instead of aborting the engine.
- **`kernel_faults: 0` is WEAK EVIDENCE and is documented as such.** The plugin's
  fault bridge is opt-in (`GST_MPP_FAULT_BRIDGE=1`) and ships OFF, so on a normal
  image that field reads `0` whether or not hardware faulted. **This work does not
  change that default.** `encoder_restarts` is the always-live signal;
  `kernel_faults` is the attribution once an operator arms the bridge, and it
  rides along because a second property read costs nothing.

The operator-facing line is greppable on `encoder-restart` and names the exact
new count and the delta, with the element named by FACTORY rather than by graph
instance name (`venc_bps` tells nobody anything):

```
WARN encoder-restart: mpph265enc recreated its MPP context — encoder-restarts 0 -> 1 (+1), kernel-faults 0 -> 3 (+3)
```

With no `kernel-faults` property the second half reads `unavailable` — an absent
instrument is STATED, never rendered as a measured zero.

Wire contract: additive-optional `status.active_encode.{encoder_restarts,
kernel_faults}` at schema `0.20.0`, bindings `2026.9.10`, published 2026-09-20
(consumers pin that registry artifact or later; a local link is not a substitute).

**Proof boundary.** Ten host tests drive two real `GstElement` subclasses
registered at test time — one with both `uint64` read-only counters, one with
`encoder-restarts` alone — so the lookup, the type check and `property::<u64>`
run against real GObject machinery; five mutations were verified RED. **No
RK3588 is present in this environment**, so the real `mpph265enc` has never
executed this code, and that the plugin's counter advances on a real silicon
fault is the plugin's own contract (proven by the 2026-09-19 fault-injection
drill), not something re-established here. Full record:
[`docs/notes/encoder-restart-observability.md`](../notes/encoder-restart-observability.md).

