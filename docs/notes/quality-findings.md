# cerastream Engine / Transport / Audio Quality Findings

Scope: the engine facade and every production concern module under
`crates/cerastream/src/engine/`; the ADR-0009 egress worker, catch-up ring,
reconnect and buffering seams; the ADR-0007 lease FSM and shipped meter
implementation; and the `cerastream-ipc` dispatch/server boundary.

Method: **verify-first**. Every finding below was confirmed against the cited
source lines. Claims without concrete `file:line` evidence were excluded.

The `Evidence` `file:line` citations describe the code **as reviewed**, and are
kept verbatim so a reader can see what was actually found rather than a
retrofitted account of it. Every P0/P1 fix has since moved those lines; read the
`Fix as landed` row for where the behaviour lives now.

Severity scale:

- **P0** — blocker: immediate correctness, safety, or field-availability risk.
- **P1** — should-fix: realistic reliability or contract violation suitable for
  one follow-up implementation todo.
- **P2** — note: bounded or defensive gap worth recording, but not a blocker.

**Every P0/P1 finding is now FIXED** (there were no P0s). Each was implemented in
its own commit together with the regression test that locks it; the per-finding
`Disposition` rows below carry the commit. The two P2 findings remain **open** —
they are recorded notes, not blockers, and were deliberately out of that todo's
scope. Proposed remedies were scoped to one follow-up implementation todo each.

---

## Findings (F1–F9)

### F1 — Config-change success conflates pipeline production with successful egress

- **Severity:** P1
- **Disposition:** **fixed** (commit `ebeb6fe`)
- **Subsystem:** engine reporting / ADR-0009 liveness / config-change gate
- **Evidence:**
  - `crates/cerastream/src/engine/pipeline.rs:100-134` — the appsink records no
    production counter; it only pushes into the catch-up ring.
  - `crates/cerastream/src/engine/egress.rs:299-303` — `FrameLiveness` advances
    only after a successful `transport.send()`.
  - `crates/cerastream/src/engine/reporting.rs:76-82` — `GateSample.frames` reads
    that egress-liveness counter.
  - `crates/cerastream/src/engine/change_policy.rs:127-141` — the gate always
    requires `frames >= GATE_MIN_FRAMES`; `links_down` cannot waive that
    prerequisite.
- **Code truth:** The config-change documentation distinguishes capture production
  from transport availability and says a link outage must not be judged as a bad
  capture configuration. The implementation has only the egress-success counter.
  A replacement pipeline that is producing while the link is already down cannot
  reach two successful sends, so it times out and rolls back despite the graph
  itself being healthy. The same counter is also reported as
  `active_encode.frames_emitted`, although it counts successful egress chunks.
- **Fix as landed:** A session-local production counter is taken at the appsink-to-ring
  boundary and drives the config-change frame leg and `active_encode.frames_emitted`;
  `GateSample` now carries `frames` (production) and `egress_frames` (delivery)
  separately, so the egress leg it waives during a link outage is the only leg the
  outage affects. `FrameLiveness` is once again exclusively the ADR-0009
  watchdog/egress signal. Regression: the outage-at-start case at the pure gate and
  end-to-end through the real transaction, plus its links-up negative control.
- **Proposed remedy:** Add one session-local producer/output counter at the
  appsink-to-ring boundary. Use that counter for the config-change frame gate and
  production reporting while retaining `FrameLiveness` exclusively for the
  ADR-0009 watchdog/egress contract. Add an outage-at-start gate regression test.

### F2 — `reload-config` can install invalid bitrate bounds and cannot apply a min-only update

- **Severity:** P1
- **Disposition:** **fixed** (commit `214e7a5`)
- **Subsystem:** live bitrate reload / IPC validation
- **Evidence:**
  - `crates/cerastream-ipc/src/dispatch.rs:122-133` — reload validation checks
    only `audio.delay_ms`; it does not validate bitrate bounds.
  - `crates/cerastream/src/engine/reload.rs:35-51` — minimum and maximum are
    mutated independently without validating the resulting pair.
  - `crates/cerastream/src/engine/lifecycle.rs:296-314` — `min_bps` is copied into
    the bitrate thread at spawn time.
  - `crates/cerastream/src/engine/pipeline.rs:243-259` — the running balancer
    updates its bounds only when `max_bps` changes; its minimum remains the
    spawn-time value.
- **Code truth:** A min-only reload updates `Session.min_kbps` but not the running
  balancer. A reload can also create `min > max`, including when only one side of
  the existing pair is supplied. If both are supplied inverted, the encoder write
  can be floored back above the newly stored maximum.
- **Fix as landed:** `engine::bitrate_bounds` resolves the COMPLETE `(min,max)` pair a
  partial reload would leave in force and rejects zero/inverted/out-of-range pairs
  BEFORE any session mutation; the live pair is published to the 20 ms balancer loop
  as one `AtomicU64`, so both bounds are live and a bounds change is observed whole.
  `cerastream-ipc` gained the structurally-decidable half of the check. Regression:
  min-only, max-only, inverted, atomic-pair, zero and out-of-range at the resolver,
  the engine handler and the dispatch boundary.
- **Proposed remedy:** Resolve the proposed complete `(min,max)` pair before
  mutating the session, reject zero/inverted/out-of-range pairs, and expose both
  live bounds to the bitrate loop through one atomic/versioned update seam. Cover
  min-only, max-only, inverted, and atomic-pair updates.

### F3 — `none` and synthetic-silence audio modes violate ADR-0007’s unavailable-only contract

- **Severity:** P1
- **Disposition:** **fixed** (commit `961e44f`)
- **Subsystem:** audio lease / program audio / meter routing
- **Evidence:**
  - `docs/adr/ADR-0007-audio-meter-lease.md:307-325` — `none / silence` is
    specified as permanently `Unavailable`, never a real level.
  - `crates/cerastream/src/engine/lifecycle.rs:97-99` — every start drives the
    meter handoff, including starts with no ALSA device.
  - `crates/cerastream/src/engine/lifecycle.rs:358-374` — `planned_alsa_device`
    returns `None` for silence and disabled plans.
  - `crates/cerastream/src/engine/audio_meter.rs:210-225` — when a live sidecar
    exists, `begin_stream` still performs the handoff even when `device` is `None`.
  - `crates/cerastream/src/engine/audio.rs:207-211,277-300` — the synthetic
    silence branch passes through the shared program `level` element.
  - `crates/cerastream/src/engine/lifecycle.rs:150-160` — the meter is then
    confirmed as streaming-owned.
- **Code truth:** With an idle sidecar present, a silence/disabled stream
  needlessly releases it and enters the streaming owner state. A silence plan can
  publish the synthetic program floor as a real streaming level, while a disabled
  plan waits for the streaming delivery timeout. Both differ from ADR-0007’s
  explicit “never a real level” row.
- **Fix as landed:** `engine::audio_meter::mode` derives one meter row from
  `resolve_audio_plan` and every lease-lifecycle call consults it. Device plans keep
  the full lease; embedded program audio keeps its live-meter path; `none`/silence
  performs no handoff, holds no reservation, never becomes the meter owner, and has
  its program-tail samples suppressed. Regression: the idle sidecar survives a
  mode-none start, the synthetic floor never reaches the wire, and the embedded row
  still publishes real streaming levels.
- **Proposed remedy:** Introduce one meter-mode gate derived from
  `resolve_audio_plan`: device plans use the full lease, embedded program audio
  uses its specified live-meter path, and `none`/silence remain parked
  `ModeNone` with program-level samples suppressed. Add matrix tests for idle,
  start, live, and stop.

### F4 — The sidecar can claim ownership after a failed open and can overlap detached release attempts

- **Severity:** P1
- **Disposition:** **fixed** (commit `4bf61e1`)
- **Subsystem:** ADR-0007 sidecar lifecycle
- **Evidence:**
  - `crates/cerastream-core/src/preview/meter_sidecar.rs:120-128` —
    `realize_open` stores the boolean result of `play_bounded` but returns `Ok`
    even when the open failed.
  - `crates/cerastream/src/engine/audio_meter.rs:46-51` — the production factory
    accepts every successful realization without checking `is_open()`.
  - `crates/cerastream-core/src/preview/audio_meter.rs:59-78` —
    `AudioMeterHost::new` assumes the sidecar is already open and declares
    `IdleMeter`/`MeterOwner::Sidecar`.
  - `crates/cerastream-core/src/preview/meter_sidecar.rs:190-199` — every bounded
    release spawns a scratch thread and detaches it on timeout.
  - `crates/cerastream-core/src/preview/meter_sidecar.rs:208-237,256-259` —
    reopen, close, and drop can initiate further NULL transitions while a timed-out
    release thread is still running.
- **Code truth:** A failed ALSA open can be represented as a confirmed sidecar
  owner. Separately, a hung NULL transition loses its join handle; subsequent
  reopen, parking, or drop can spawn another transition against the same pipeline.
  That weakens both the positive-ack and single-effect-owner guarantees.
- **Fix as landed:** `MeterSidecarPipeline` carries an explicit `SidecarState`
  (`Closed`/`Open`/`ReleaseInFlight(rx)`). A timed-out release RETAINS its receiver,
  so the next call resumes the outstanding transition instead of spawning a second
  one, and a vanished worker lands `Closed` rather than stranding the sidecar. A
  failed initial open is refused at the factory boundary as
  `GraphError::NotPlaying`, so no host is built for a device that was never
  acquired. Regression: refused failed open, retained-and-resumed release, dropped
  worker, no-second-transition through the public surface, and a healthy
  close/reopen control.
- **Proposed remedy:** Give `MeterSidecarPipeline` one explicit lifecycle state
  (`Closed`, `Open`, `ReleaseInFlight`) with a retained completion handle. Reject a
  failed initial open at the factory boundary and prevent a second NULL transition
  while one is outstanding. Add failed-open and release-timeout/reopen tests.

### F5 — A long RPC blocks event forwarding on that IPC connection

- **Severity:** P1
- **Disposition:** **fixed** (commit `e318f35`)
- **Subsystem:** IPC server / dispatch
- **Evidence:**
  - `crates/cerastream-ipc/src/server.rs:155-202` — the connection’s only
    `select!` loop awaits `process_request` inline in the inbound-line arm.
  - `crates/cerastream-ipc/src/server.rs:208-269` — `process_request` awaits
    `handle_method` through completion before returning to event polling.
  - `crates/cerastream-ipc/src/dispatch.rs:186-238` — `start` and
    `change-config` await the engine directly.
  - `crates/cerastream/src/engine.rs:132-141` — `change-config` has a declared
    worst-case bound of 65 seconds.
  - `crates/cerastream-ipc/src/bus.rs:22-25` — event retention is bounded at
    1024 envelopes.
- **Code truth:** While one connection waits on `start` or `change-config`, that
  connection cannot forward status, config-phase, audio-level, or error events.
  This defeats the advertised request/event multiplexing precisely during the
  longest and most operationally important calls, and can eventually produce a
  lagged subscriber.
- **Fix as landed:** The connection's dispatch is started rather than awaited and
  polled by its own `select!` arm, so events keep flowing during a long RPC. At most
  one dispatch per connection is kept (the inbound arm is guarded on it), preserving
  request-order replies and the single writer; `drive_inflight` is cancellation-safe
  because the boxed future lives in the connection state. Regression: an event
  published during a blocked engine method arrives BEFORE that method's reply, and
  two pipelined requests are still answered in order.
- **Proposed remedy:** Keep at most one in-flight dispatch future per connection,
  but poll its completion as a separate `select!` arm so event forwarding remains
  live. Preserve single-writer response ordering and existing handshake/subscription
  state. Add a test with a blocked engine method and an event delivered before the
  RPC reply.

### F6 — Capture rebind holds the global engine mutex across bounded GStreamer probing

- **Severity:** P1
- **Disposition:** **fixed** (commit `ead8f74`)
- **Subsystem:** engine capture reconciliation
- **Evidence:**
  - `crates/cerastream/src/engine.rs:535-543` — responsive controls and watchdog
    reads depend on short `inner` critical sections.
  - `crates/cerastream/src/engine/capture_rebind.rs:211-277` —
    `capture_rebind_tick` holds `inner` while processing every rejoin.
  - `crates/cerastream/src/engine/capture_rebind.rs:302-320` — the locked path
    invokes probe-and-realize work.
  - `crates/cerastream/src/engine/capture_rebind.rs:36-40` — each rebind probe may
    wait 500 ms.
- **Code truth:** One returning device can block every `inner` consumer for the
  full probe, graph realization, and state synchronization window. Multiple
  rejoins are processed serially under the same lock. This contradicts the
  facade’s short-critical-section design and can delay IPC controls and watchdog
  health reads.
- **Fix as landed:** The rebind tick is split into three phases: the lock covers the
  decisions and snapshots each rejoin into a `RebindJob`; the probe and realize run
  unlocked; the commit reacquires and applies only if `session_id` — the generation —
  still matches, tearing a stale leg back out otherwise. Regression: `list-devices`
  and the watchdog read taken while a slow probe is provably still running, and a
  probe whose session is replaced mid-flight is discarded.
- **Proposed remedy:** Snapshot a session generation plus rebind work under the
  mutex, perform probe/realization outside it, then reacquire and commit only if
  the same session and degraded slot still exist. Add a slow-probe test proving
  `list-devices`/watchdog access remains responsive and stale work is discarded.

### F7 — Capture realization bypasses the repository’s checked property application seam

- **Severity:** P1
- **Disposition:** **fixed** (commit `a1caf91`)
- **Subsystem:** capture graph realization / typed-error discipline
- **Evidence:**
  - `crates/cerastream/src/engine/capture.rs:127-141` — production capture
    realization applies non-caps properties with `set_property_from_str`.
  - `crates/cerastream/src/engine/capture.rs:186-201` — the preflight probe
    repeats the same unchecked property path.
  - `crates/cerastream-core/src/graph/properties.rs:1-14` — the repository
    documents that unknown or unparseable properties panic and provides the typed
    replacement.
  - `crates/cerastream-core/src/graph/properties.rs:40-72` —
    `apply_properties` maps those failures to `GraphError::Property`.
- **Code truth:** The general graph realizer has already eliminated this panic
  class, but capture legs use a parallel manual realizer and probe. An image/plugin
  property drift can therefore abort the daemon instead of producing a typed leg
  build failure.
- **Fix as landed:** Both capture realization and the capture pre-flight probe apply
  properties through `graph::properties::apply_properties`, with `GraphError` mapped
  to `EngineError::Internal` so a drifted non-selected device is a skipped leg while
  the selected one still fails the start. Regression: unknown-property and
  unparseable-value on both paths, a proof that a refused element never reaches the
  program pipeline, and an accepted-property control.
- **Proposed remedy:** Reuse `apply_properties` in both capture realization and
  capture preflight, map `GraphError` to `EngineError`, and add unknown-property
  and unparseable-value tests proving neither path panics.

### F8 — The egress join-timeout path temporarily breaks exclusive transport ownership

- **Severity:** P2
- **Disposition:** open
- **Subsystem:** ADR-0009 bounded shutdown
- **Evidence:**
  - `docs/adr/ADR-0009-transport-survivability.md:698-715` — one exclusive worker
    owns all live `send`/`start`/`stop`, and shutdown must be bounded.
  - `crates/cerastream/src/engine/egress.rs:379-395` — a join timeout detaches the
    still-running worker and returns `false`.
  - `crates/cerastream/src/engine/teardown.rs:58-68` — teardown ignores that
    result and immediately invokes `transport.stop()` outside the worker.
- **Code truth:** The normal path is correct: the worker exits, is joined, and the
  stopped session closes the transport. Only the deadline-overrun path calls
  `stop` while the detached worker may still be inside `send`. The transport
  Arc/reaper guards likely prevent a native-handle use-after-free, which keeps this
  at P2, but the ADR’s single-owner invariant is no longer literally true.
- **Proposed remedy:** Return a typed join outcome and give timeout shutdown one
  explicit emergency-close protocol. Ordinary `Transport::stop` should run only
  after worker completion; the emergency path should be documented and
  concurrency-tested as the sole exception.

### F9 — A panicked bounded teardown is treated as successful completion

- **Severity:** P2
- **Disposition:** open
- **Subsystem:** config-change teardown
- **Evidence:**
  - `crates/cerastream/src/engine/teardown.rs:83-95` —
    `timeout(deadline, join)` matches every `Ok(_)` as success, including
    `Ok(Err(JoinError))` when the blocking teardown task panicked.
  - `crates/cerastream/src/engine/config_change.rs:157-171` — an `Ok` teardown
    result permits the transaction to proceed into barrier/build/start.
- **Code truth:** There is no currently evident routine panic site inside
  `Session::teardown`, so this is defensive rather than an observed failure.
  Nevertheless, a teardown panic is the case in which resource release is least
  trustworthy, and it is currently classified as proof that replacement may
  proceed.
- **Proposed remedy:** Match `Ok(Ok(()))` only. Map `Ok(Err(join_error))` to a
  typed teardown failure, log the join error, and drive the same terminal-idle
  path as a teardown timeout. Add a panicking teardown-task seam test.

---

## Severity roll-up

| ID | Finding | Severity | Disposition |
|---|---|---|---|
| F1 | Config gate conflates production with successful egress | **P1** | **fixed** (`ebeb6fe`) |
| F2 | Live bitrate reload can install stale/invalid bounds | **P1** | **fixed** (`214e7a5`) |
| F3 | `none`/silence meter mode violates ADR-0007 | **P1** | **fixed** (`961e44f`) |
| F4 | Sidecar can claim failed opens and overlap release attempts | **P1** | **fixed** (`4bf61e1`) |
| F5 | Long IPC request blocks event forwarding | **P1** | **fixed** (`e318f35`) |
| F6 | Capture rebind probes under the global engine mutex | **P1** | **fixed** (`ead8f74`) |
| F7 | Capture realization bypasses checked property application | **P1** | **fixed** (`a1caf91`) |
| F8 | Egress join-timeout breaks exclusive ownership temporarily | P2 | open |
| F9 | Panicked bounded teardown is treated as success | P2 | open |

There are **no P0 findings**. The normal streaming and reconnect path remains
substantially hardened; the P1 set consisted of bounded, independently implementable
corrections rather than a request to redesign the engine — and all seven are now
implemented, one commit each, every one landing with the regression test that locks
it.

The two P2 rows stay **open** on purpose. Both are defensive rather than observed
(F8's ordinary path is correct and its Arc/reaper guards likely prevent the unsafe
outcome; F9 has no currently evident panic site), and neither was in the P0/P1
remediation scope. They remain recorded notes for a future bounded pass.

---

## Subsystem coverage and clean verdicts

| Reviewed subsystem | Verdict |
|---|---|
| Engine facade, session assembly and lifecycle | Findings F1, F2 and F9. No additional facade/session findings. Lifecycle serialization correctly claims `Starting` under one lock and keeps blocking connect/PLAYING work off the async worker (`engine/lifecycle.rs:35-63,105-147`). |
| Transactional `change-config` policy | F1 and F9 apply. The in-flight RAII claim, one rollback attempt, known-good-only rollback, and terminal-idle escalation are otherwise **clean** (`engine/config_change.rs:80-89,190-227,315-340`). |
| ADR-0009 catch-up ring | **Clean.** One deque carries retained and unsent chunks, capacity is bounded, replay is cursor-based, and skip-to-live clears atomically (`engine/catchup.rs:170-217,223-257,307-350`). |
| ADR-0009 live egress/reconnect path | F1 affects the reporting gate and F8 affects only deadline-overrun shutdown. The ordinary path is **clean**: appsink only pushes, the worker alone drives send/reconnect/replay, and only successful sends record egress liveness (`engine/pipeline.rs:100-134`; `engine/egress.rs:170-336`; `engine/transport.rs:97-170`). |
| Egress detector, resume policy, buffering and TS discontinuity | **Clean.** The stale-RTT/depth detector, rewind calculation, edge log, spool interleave, and one-mark discontinuity logic remain internally coherent (`engine/egress_signals.rs:34-104`; `engine/buffering.rs:59-160`; `engine/types.rs:42-94`). |
| Pure ADR-0007 lease FSM | **Clean.** Reply generations are fenced before transition matching, every accepted transition advances the generation, and invalid controls remain typed at the machine boundary (`cerastream-core/src/preview/audio_lease.rs:230-386`). |
| Shipped meter sidecar and coordinator | Findings F3 and F4. Selection preference, delivery-based demotion, reservation identity matching, and streaming latest-wins bridge are otherwise **clean** (`engine/audio_meter.rs:106-199,300-369`; `engine/audio_meter/reservation.rs:56-138`; `engine/audio_meter/demotion.rs:39-108`; `engine/meter_bridge.rs:23-40`). |
| Program audio and ALSA preflight | F3 applies to mode routing. The bounded typed ALSA preflight and device-to-silence actuator are otherwise **clean** (`engine/audio/preflight.rs:33-81`; `engine/audio.rs:358-383`). |
| IPC dispatch/server | Finding F5. Parameter deserialization, handshake gating, and engine-error mapping are otherwise **clean** (`cerastream-ipc/src/dispatch.rs:136-160,163-289`). |
| IPC framing, protocol envelopes and event sequence assignment | **Clean.** NDJSON input is size-bounded, malformed within-cap input is recoverable, and per-topic event sequence assignment is centralized (`cerastream-ipc/src/codec.rs:16-41`; `cerastream-ipc/src/protocol.rs:60-159`; `cerastream-ipc/src/bus.rs:72-81`). |
| Capture resolution, resilience and rebind | Findings F6 and F7. Mode resolution, selected-device scoping, degraded-leg bookkeeping, and stable-identity rejoin policy are otherwise **clean** (`engine/capture/resolve.rs:45-143`; `engine/capture_rebind.rs:89-123`; `engine/capture_resilience.rs:200-264`). |
| Device projection and held-libuvc reconciliation | **Clean.** Held records are lifetime-scoped to live legs/idle preview, and fresh registry records cannot erase cached identity or per-media mode ladders (`engine/held_devices.rs:84-149`; `engine/devices.rs:153-240`). |
| Hardware, decoder/GOP and encoder preflight concerns | **Clean.** Hardware detection fails safe to Generic, passthrough probes fail closed, and vendor encoder crashes are isolated to the bounded child process (`engine/hardware.rs:50-90`; `engine/probe.rs:25-142`; `engine/encoder_probe.rs:100-197`). |
| Preview concern modules | **Clean.** Session/idle handoff is serialized, idle shutdown is bounded, publisher activation carries the live MSE init, and post-probe failures are surfaced through the typed preview path (`engine/preview_leg.rs:159-213,354-390`; `engine/preview_publish.rs:218-294,336-389`). |
| Network-ingest concern | **Clean for the reviewed seams.** Dynamic pads are media-classified and embedded audio is built only when requested (`engine/network.rs:61-92,167-247,250-337`). |

---

## Confirmed strengths

- **No direct transport call remains in the appsink callback.** The callback maps
  and enqueues bytes, always returning success, so transport faults cannot propagate
  upstream as capture/audio flow errors (`engine/pipeline.rs:100-134`).
- **The catch-up memory bound is structural.** Retained-sent and unsent data share
  one queue and one byte budget; there is no unbounded live queue beside replay
  (`engine/catchup.rs:93-119,170-217`).
- **Reconnect success is not announced as resumed media.** The status event waits
  for the first successful post-connect send (`engine/egress.rs:299-313`).
- **The audio lease has a real generation fence.** Late acknowledgements cannot
  advance a superseded handoff (`cerastream-core/src/preview/audio_lease.rs:241-247`).
- **The IPC crate remains dispatch-only.** Business behavior stays behind
  `EngineControl`; validation and wire mapping do not import engine/core internals
  (`cerastream-ipc/src/engine.rs:23-32`; `cerastream-ipc/src/dispatch.rs:1-7`).

---

## Review boundary

This was a static architecture review. It does not replace the existing board link
drill for ADR-0009 or hardware audio-device drills for ADR-0007.

The review itself changed nothing. The P0/P1 remediation that followed it changed
code and tests, and this register records where — but no finding above was closed
on hardware. F1's link-outage gate, F3's meter rows, F4's sidecar lifecycle and
F6's rebind timing are all proven against fakes and injected seams on a dev host,
which is what the findings themselves were derived from. The standing board drills
are unaffected and still owed.
