# Note: capture-leg resilience — signal-less legs degrade, hotplug rebinds

**Status:** decided (Todo 35, L6). Design gate ahead of implementation, per the
plan's DESIGN-FIRST requirement. The characterization test
(`engine/tests/capture_resilience.rs`) pins the pre-fix behavior; this note fixes
the policy the implementation realizes.

## Context

The engine splices one capture leg per discovered video device onto a shared
`fallbackswitch` (`engine/build.rs`: "Real capture legs — one per discovered
video device"), so every `list-devices` id is a valid `switch-input` target. It
then brings the WHOLE program pipeline to PLAYING in one shot
(`engine/lifecycle.rs::start_impl`, the offloaded `set_state(Playing)` + 5 s
`state()` wait).

That atomic transition is the bug. A signal-less HDMI leg's `v4l2src` fails caps
negotiation (`not-negotiated (-4)`) at PLAYING; because the transition is atomic
across every leg, the aggregate `state()` query fails and the ENTIRE start fails
(`pipeline did not reach PLAYING`), even though every other leg — and the
always-present test-pattern fallback — was healthy. This is the exact
`device-stability-wrapup/learnings.md:1339-1349` deferral: starting the RØDE
capture ALSO builds a leg over the signal-less `/dev/video0` (`rk_hdmirx`), and
that one dead leg takes the whole graph down.

`Engine::reconnect_tick` (`engine/transport.rs`) recovers the SRT transport only,
never capture: a mid-stream device vanish is not repaired at all.

## Decision

### 1. A signal-less leg DEGRADES instead of failing the start

Pre-flight each capture leg's readiness BEFORE splicing it into the program
pipeline, mirroring the existing device pre-flight `probe_alsa_open`
(`engine/audio.rs`) and the GOP probe (`engine/probe.rs`). The probe realizes the
leg's source chain into a throwaway pipeline feeding an `appsink` and requires an
actual FRAME within a bound — NOT merely the PLAYING state. This is load-bearing:
a signal-less `rk_hdmirx` v4l2src negotiates its advertised caps and reaches
PLAYING while emitting no frames (confirmed on the board), so a "reached PLAYING"
check alone would mis-classify a dead HDMI input as playable and leave the stream
frozen on it. A leg that yields no frame is NOT spliced into the live graph — it
degrades to a placeholder. The always-present test-pattern fallback legs
(`LEG_A`/`LEG_B`) provide pattern fill per the current mixer semantics, so the
stream continues on the remaining legs. Because only frame-producing legs ever
enter the program pipeline, the whole-pipeline PLAYING transition can no longer
fail (or freeze) on a dead leg.

The degrade/fatal decision is a PURE function, `plan_capture_start`, over each
capture leg's readiness (`engine/capture_resilience.rs`):

- **no signal-less legs** → `Proceed` (splice all, unchanged path);
- **≥ 1 playable capture leg** → `Degraded { degraded }` (drop the signal-less
  legs, keep the stream);
- **zero playable capture legs** (every real source signal-less) →
  `Fatal { unavailable }` — the typed start failure.

The readiness itself comes from an injectable probe seam on the engine (real
GStreamer preroll in production; a fake readiness map in tests), the same
`#[cfg(test)]` factory pattern as `test_session_factory`. This is what lets the
new behavior be proven red→green with fake legs, no hardware.

### 2. Only-source-missing keeps the typed failure (negative case)

The degraded policy applies ONLY when at least one other capture leg can play. A
single-device pipeline whose ONLY requested source is signal-less has no playable
capture leg, so `plan_capture_start` returns `Fatal` and the start fails with the
typed `cerastream.params.invalid` error (stable `capture-source-unavailable:`
prefix, the same wire-contract shape as `audio-device-unavailable:`). The
internal test-pattern fallback legs do NOT count as "a playable real source" — a
stream that requested a real capture must not silently become a colour-bars
stream. This preserves the existing single-device failure semantics exactly.

Build/splice failures (element construction, unresolvable format/decoder) keep
their current behavior: a splice failure of the explicitly-selected device is
still fatal, a non-selected one is still skipped. The probe is additive — it only
adds the PLAYING-readiness gate on top.

Capture intent is also per-device at this boundary. The explicit pipeline family
is used for the effective selected device (the requested `input_id`, or the first
device when no ID was supplied). Every non-selected fallback is resolved as
`Auto` from its own caps for both initial splice and hotplug rebind. This prevents
a selected MJPEG request from constructing an `image/jpeg`-capped leg for a raw
onboard device while preserving fatal selected-device failures.

### 3. Mid-stream vanish → bounded rebind on return (hotplug-driven)

`Engine::capture_rebind_tick`, driven from the `run.rs` supervision loop
alongside the existing ticks, reconciles the live session's capture legs against
the hotplug `DeviceRegistry` (fed by the `GstDeviceMonitor` `DeviceEvent`s — the
SAME device-monitor stream `list-devices` and the audio meter already consume, no
parallel mechanism):

- a live leg whose device VANISHED from the registry is torn down and recorded as
  degraded (the fallbackswitch fails over to a remaining leg / pattern fill);
- a previously-degraded device that RETURNS and probes playable is re-spliced onto
  the live switch, under a bounded per-device attempt budget so a device that
  flaps on the edge of readiness can never spin the loop.

### 4. Degraded state is visible — no silent frame-freeze

The degrade path is never silent:

- the active input is re-pointed to a playable leg, so the streaming `Status`
  reports a live `active_input`, `pipeline_playing: true`, and an advancing
  `frames_emitted` — the stream is demonstrably NOT frozen;
- an `Event::Error` notice (`ProcessErrorCode::CaptureVideoError`, engine source,
  a `capture input '<id>' unavailable (no signal); streaming continues …` reason)
  is published on both start-degrade and mid-stream vanish — the same non-fatal
  notice pattern the bus watch (`engine/pipeline.rs::bus_loop`) and the reconnect
  backstop already use. A health consumer renders this as DEGRADED-not-dead.

The engine tracks the degraded set internally on the session. A richer additive
`active_encode.degraded_inputs` wire field is a deliberate FUTURE addition, held
back here to avoid a schema bump immediately after the 0.8.0 bindings publish
(Todo 22 / PR #63); the `Event::Error` notice already satisfies the
"visible via existing events" requirement without moving the wire schema.

### 5. Operator source is re-promoted when it returns (PR #66)

Decision §3 tears a vanished active leg down and fails the fallbackswitch over to
a remaining leg. On its own that is not enough: when the SAME hardware returns —
possibly renumbered to a NEW engine device id after the replug — the returning
leg was re-spliced but the active pad stayed on the fallback, so the operator's
chosen source silently stopped being live. PR #66 closes that gap.

The engine now tracks the operator's *intended* active source (`ActiveIntent`)
distinctly from the currently-active leg, matched by the reboot-stable device
identity (`stable_id`, the same published field the CeraUI source list keys on),
falling back to the raw engine device id when no stable identity is available so
a same-id return still matches. On a hotplug rejoin (`capture_rebind_tick`):

- the returning device is re-promoted to the ACTIVE pad — not merely re-spliced —
  with a visible status event, so the operator's selection resumes automatically;
- **unless** the operator explicitly switched to a different source during the
  outage — an explicit `switch-input` supersedes the intent, and the returned
  original is re-spliced as a fallback leg but NOT re-promoted;
- a RENUMBERED return (new engine id, same hardware) is reconciled by stable
  identity alongside the existing same-id path, so the new node is matched to the
  intent and promoted; a genuinely different device (no stable-identity match) is
  never adopted.

This is additive: it reuses the already-published `stable_id` (no IPC/schema
change, no npm publish). CeraUI's routing seam performs the symmetric recovery on
the persisted `config.source` id (self-heal across a renumber — CeraUI PR #197),
so the engine promotion and the UI's saved-selection resolution agree on the same
stable identity.

## Consequence

- Starting a stream on a board with a signal-less HDMI-RX input alongside a live
  USB capture succeeds DEGRADED instead of failing — the RØDE path is no longer
  blocked by the `/dev/video0` leg.
- The whole-pipeline PLAYING transition only ever sees legs that individually
  reached readiness, so no single leg can fail the aggregate.
- The device pre-flight double-opens a device (probe, then the real leg) exactly
  as the ALSA audio path already does (`probe_alsa_open` → `attach_device_audio`);
  the probe uses a short bound and a clean NULL teardown to minimise the re-open
  window.

## Non-goals (explicit)

- **No new mixer features.** The `fallbackswitch` semantics, the switch engine,
  and pattern-fill behavior are untouched; degrade reuses the existing fallback,
  it does not add compositing, PiP, or any new switch mode.
- **No change to the only-source-missing failure semantics.** A single missing
  source still yields the typed start error.
- **No physical mid-stream signal-return verification here.** Board QA proves the
  DEGRADED-START software behavior (health degraded-not-dead with a second live
  leg). Plugging a real signal back in mid-stream to confirm the physical rejoin
  is deferred to the H3 hardware drill (Todo 42), where an operator is present.
- **No schema/bindings change.** Degraded state rides existing events; the richer
  `degraded_inputs` field is deferred (see Decision §4).
