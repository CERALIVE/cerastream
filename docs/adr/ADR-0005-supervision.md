# ADR-0005: Process Supervision and Reconnect Strategy

## Status

Accepted

## Context

cerastream runs as a long-lived `systemd` `Type=notify` service (`cerastream.service`,
`WatchdogSec=90`, `Restart=on-failure`). Two questions arise at the boundary between the
engine and the OS process supervisor:

1. **Who owns process restart?** CeraUI's backend connects to the engine over a Unix
   socket. If the engine crashes, should CeraUI respawn it, or should systemd?
2. **What happens when the transport send fails mid-stream?** The appsink callback runs
   on the GStreamer streaming thread. If `tx.send()` returns `Err` (receiver dropped or
   transport gone), should the engine attempt an in-process reconnect before escalating
   to a process restart?

## Decision

### Part 1 — systemd is the sole restart authority

`systemd` owns process restart. CeraUI is **observe-and-notify only**: on a dropped
control socket it reconnects with capped exponential backoff, re-runs `hello`, and
re-issues `subscribe-events`. It **must never respawn** the engine process — that would
re-introduce a dual-restart race where both CeraUI and systemd attempt to bring up the
engine simultaneously.

The watchdog ping (`WATCHDOG=1`) is **gated on frame liveness** while streaming (the
zombie-encode detector in `crates/cerastream-core/src/liveness.rs`). When frame
production stalls mid-stream, the ping is withheld; systemd kills and respawns the
process after `WatchdogSec=90`. The engine is always healthy while idle (no stream
running), so idle periods never trigger a watchdog kill.

The run loop observes watchdog eligibility on every supervision tick. Attempts made
while unhealthy retain the configured cadence so a stalled stream cannot flood the
journal, but the first transition back to healthy bypasses that cadence and sends
`WATCHDOG=1` immediately. This recovery edge is load-bearing: an acknowledged `stop`
makes the engine healthy by removing the session, but does not otherwise wake a
cadence anchored to the last withheld attempt. Waiting for that cadence can let
systemd's unchanged deadline expire while the process is already idle.

### Part 2 — in-process reconnect on transport send failure (robustness pass, 2026-06-19)

**Before:** when the appsink callback's `tx.send()` returned `Err`, the engine returned
`FlowError::Error` and waited for the watchdog/systemd path. This meant a transient
transport blip (e.g. a brief network interruption) always required a full process restart
and a new systemd-managed startup sequence.

**After:** `tx.send()` `Err` raises a non-blocking `Arc<AtomicBool>` reconnect request
(Release store) in addition to returning `FlowError::Error`. The `run` loop drains it
each tick via `Engine::reconnect_tick()`, which advances one episode through the existing
`ReconnectController` (`cerastream-transport::reconnect`) by **at most one attempt per
tick**:

1. Exponential backoff, carried as a *deadline* in `ReconnectSchedule` — the tick returns
   immediately until it comes due
2. `transport.stop()`
3. `transport.start(cfg)`

On `ReconnectOutcome::Reconnected`, `FrameLiveness` is re-armed so the watchdog gets a
fresh stall window and the resumed flow is not immediately killed.

On `Exhausted` or `Permanent` (after the `with_defaults()` 10-attempt window), the
engine publishes a terminal `Event::Error { SrtConnectionLost }` and leaves liveness
stalled, deferring to the watchdog/systemd restart backstop.

**Concurrency constraint:** `reconnect_tick` must **never block the supervision thread**,
and must not hold `inner` while working (watchdog pings and IPC calls take `inner`). It
snapshots `{transport Arc, cfg clone, episode, liveness Arc}` under a short lock, drops
it, runs at most one connect attempt, then re-acquires briefly to write the advanced
episode back. `ReconnectEpisode` (the controller + its schedule, which are always advanced
together) derives `Copy`, making the copy-out/advance/copy-back clean.

Releasing `inner` is necessary but **not sufficient**: the loop that pets the watchdog and
observes SIGTERM is the *same single thread* that calls `reconnect_tick`, so a blocking
backoff starves both regardless of who holds the lock. The bounded window's cumulative
backoff is ~181 s (1+2+4+8+16+30×5) — past `WatchdogSec=90` **and** past the default 90 s
`TimeoutStopSec`. Sleeping it out inside one call therefore made systemd SIGABRT the
engine mid-window with no `WATCHDOG withheld` diagnostic (the ping branch was never
reached) and no `SrtConnectionLost` event, and degraded `systemctl stop` from 0.5 s into a
90 s stop-sigterm timeout ending in SIGKILL. `ReconnectSchedule` exists to make that
structurally impossible; `drive_reconnect` retains the blocking form for the pure
conformance tests only.

**No infinite loop:** after an episode exhausts, the controller is in `Failed` state.
`reconnect_tick` short-circuits on `state() == Failed`, so a re-raised flag cannot reset
the bounded window. The 10-attempt cap is the existing `with_defaults()` window; no new
cap was invented.

## Consequences

**Positive**

- Transient transport blips (brief network interruption, momentary send-buffer overflow)
  recover in-process without a full systemd restart cycle. The stream resumes faster and
  without the ~5 s startup overhead.

  > **Correction (ADR-0009 §9.5).** As shipped, this bullet holds only when
  > `spool.enabled = true`, which is **not** the default. With the default
  > `spool.enabled = false`, a failed `transport.send()` makes `egress_chunk` return
  > `false`, the appsink returns `FlowError::Error`, and the pipeline is dead before
  > the reconnect runs — so a *successful* reconnect cannot resume the stream and the
  > watchdog→systemd restart is still what recovers it. This ADR's own "After:"
  > paragraph records the coupling honestly (the reconnect request is raised *"in
  > addition to returning `FlowError::Error`"*); this Consequences bullet was never
  > reconciled with it.
  >
  > [ADR-0009](ADR-0009-transport-survivability.md) is the change that makes the
  > claim true for the shipped default, and it has **landed**: survivability is now
  > unconditional (the appsink no longer returns `FlowError::Error` for a transport
  > fault — it only pushes onto a bounded RAM catch-up ring) and egress liveness is
  > recorded only on a successful `transport.send()`. ADR-0009 binds none of this
  > ADR's four constraints below — it re-arms liveness on the first successful send
  > after `Reconnected`, which is a strictly stronger reading of the last one.
- The watchdog/systemd path remains the backstop for persistent failures. The two layers
  are complementary, not competing.
- The reconnect logic is testable without GStreamer: `ReconnectArm` is a borrow-struct
  with an injectable `Clock` seam, driven by `SpyTransport` in unit tests.

**Negative / costs (accepted)**

- `reconnect_tick` adds a tick-level check to the `run` loop. The check is a single
  atomic load when no reconnect is pending — negligible cost.
- The backoff must stay a deadline, never a sleep, on the supervision thread — and the
  `inner` lock must not be held while it is pending. Both are load-bearing; violating
  either starves the watchdog ping.

## Constraints this ADR binds on downstream work

- **CeraUI must never respawn the engine.** The control-socket reconnect loop (ADR-0002
  §6) is the only client-side recovery action.
- **The reconnect step must not block, and must not hold `inner` across backoff.** It runs
  at most one connect attempt per call and carries the backoff as a deadline. Any refactor
  that sleeps the window — or holds the lock across it — starves the watchdog ping and
  swallows SIGTERM. Locked by
  `schedule_never_blocks_a_window_that_outlives_the_watchdog`.

  > **Where it runs changed (ADR-0009 §7.2/§7.6), the constraint did not.** The step
  > is now driven by the session's exclusive egress worker (`reconnect_step`), not by
  > the `run` supervision loop, because that worker is the sole owner of
  > `transport.send`/`start`/`stop` and a single unpaced `srt_send` was measured
  > blocking ~2.0 s. The supervision loop performs no egress work at all, which makes
  > this constraint easier to hold, not harder.
- **The 10-attempt cap is the `with_defaults()` window.** Do not add a separate cap or
  reset the controller on a re-raised flag after exhaustion.
- **Liveness re-arm is required on `Reconnected`.** Without it, the watchdog kills the
  process immediately after a successful reconnect (the stall window started at the
  original `tx.send()` failure and has not been reset).

  > **Read strictly (ADR-0009 §7/§9.5): the re-arm is the first genuinely successful
  > `transport.send()` after the reconnect, not the connect itself.** That still
  > satisfies this constraint — the stall window is reset before it can expire on a
  > link that actually came back — while refusing to buy a watchdog window for a
  > socket that connected and immediately failed again.
