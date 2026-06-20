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

### Part 2 — in-process reconnect on transport send failure (robustness pass, 2026-06-19)

**Before:** when the appsink callback's `tx.send()` returned `Err`, the engine returned
`FlowError::Error` and waited for the watchdog/systemd path. This meant a transient
transport blip (e.g. a brief network interruption) always required a full process restart
and a new systemd-managed startup sequence.

**After:** `tx.send()` `Err` raises a non-blocking `Arc<AtomicBool>` reconnect request
(Release store) in addition to returning `FlowError::Error`. The `run` loop drains it
each tick via `Engine::reconnect_tick()`, which drives one episode through the existing
`ReconnectController` (`cerastream-transport::reconnect`):

1. `transport.stop()`
2. Exponential backoff (injectable `Clock` seam; production uses `RealClock`)
3. `transport.start(cfg)`

On `ReconnectOutcome::Reconnected`, `FrameLiveness` is re-armed so the watchdog gets a
fresh stall window and the resumed flow is not immediately killed.

On `Exhausted` or `Permanent` (after the `with_defaults()` 10-attempt window), the
engine publishes a terminal `Event::Error { SrtConnectionLost }` and leaves liveness
stalled, deferring to the watchdog/systemd restart backstop.

**Concurrency constraint:** `reconnect_tick` does **not** hold `inner` across the
blocking backoff (watchdog pings and IPC calls take `inner`). It snapshots
`{transport Arc, cfg clone, controller, liveness Arc}` under a short lock, drops it,
drives the backoff, then re-acquires briefly to write the advanced controller back.
`ReconnectController` derives `Copy`, making the copy-out/drive/copy-back clean.

**No infinite loop:** after an episode exhausts, the controller is in `Failed` state.
`reconnect_tick` short-circuits on `state() == Failed`, so a re-raised flag cannot reset
the bounded window. The 10-attempt cap is the existing `with_defaults()` window; no new
cap was invented.

## Consequences

**Positive**

- Transient transport blips (brief network interruption, momentary send-buffer overflow)
  recover in-process without a full systemd restart cycle. The stream resumes faster and
  without the ~5 s startup overhead.
- The watchdog/systemd path remains the backstop for persistent failures. The two layers
  are complementary, not competing.
- The reconnect logic is testable without GStreamer: `ReconnectArm` is a borrow-struct
  with an injectable `Clock` seam, driven by `SpyTransport` in unit tests.

**Negative / costs (accepted)**

- `reconnect_tick` adds a tick-level check to the `run` loop. The check is a single
  atomic load when no reconnect is pending — negligible cost.
- The `inner` lock must not be held across the backoff sleep. This is enforced by the
  snapshot-and-drop pattern; violating it would deadlock the watchdog ping.

## Constraints this ADR binds on downstream work

- **CeraUI must never respawn the engine.** The control-socket reconnect loop (ADR-0002
  §6) is the only client-side recovery action.
- **`reconnect_tick` must not hold `inner` across backoff.** The snapshot-and-drop
  pattern is load-bearing; any refactor that holds the lock across a sleep will deadlock
  the watchdog.
- **The 10-attempt cap is the `with_defaults()` window.** Do not add a separate cap or
  reset the controller on a re-raised flag after exhaustion.
- **Liveness re-arm is required on `Reconnected`.** Without it, the watchdog kills the
  process immediately after a successful reconnect (the stall window started at the
  original `tx.send()` failure and has not been reset).
