# Retained program-session teardown [EXISTS]

## Defect and host reproduction

The old `teardown_bounded` moved the whole Session into `spawn_blocking`, then
passed the join handle by value to a timeout. After five seconds it returned only
`TeardownTimeout`. The native task still owned the Session, but the engine had no
completion handle. `terminal_idle` cleared admission state and rearmed preview;
a subsequent independent `start` could build another session. The watchdog also
treated the absent live-session slot as healthy.

The host regression drives real `EngineControl::start` and `change_config` through
the existing fake-session factory. Its graph runs `videotestsrc → appsink`, with
the callback held on an explicitly releasable channel. The fake program sink skips
EOS; the real graph's NULL transition still waits for the blocked source task.
Each graph owns one UDP socket in that callback and another in its transport.
Weak GObject references, socket inode links under `/proc/self/fd`, and source task
wait channels independently observe ownership.

Before the fix, three cycles retained **1 → 2 → 3 graphs** and **2 → 4 → 6 sockets**.
The second start returned `Ok(Streaming)` while the first graph remained alive.
Active preview demand made 21 idle-build attempts during that unresolved teardown.
After the fix, the repeated requests retain **one graph and two sockets** and the
second start returns `AlreadyStreaming`. Cleanup explicitly releases every fixture
gate and requires graph finalization and socket reclamation.

These are conditional native-stop fault injections, not evidence that a particular
camera, driver or board spontaneously wedges. Production fd/byte cost and failure
frequency are unmeasured. Growth was event-driven, not a fixed-cadence retry loop.

## Ownership and admission

`Inner::retiring` retains a single `SessionRetirement`. Under lifecycle → inner
lock ordering, retirement replaces live ownership before the lock is released or
the caller awaits. Dropping a waiting RPC future does not drop this owner.

All three config-change teardown sites use the same mechanism. Release means:

1. Ordered pipeline teardown, including successful NULL and control-thread joins.
2. Egress worker completion, not the ordinary-stop detached-join fallback.
3. Session field destruction, including the independent program-audio bridge's
   NULL transition and the transport destructor's native-handle reaper join.
4. Meter handback and preview-leg cleanup/rearm on the retained blocking task.

Only a successful completed task releases the admission fence. Native failure
retains the failed Session; a task panic latches the fence rather than pretending
to acknowledge release. No driver cancellation or forced native resource reuse is
introduced. Preview's existing session-mode fence remains set until cleanup, and
the engine's `LegControl` adapter returns `device-busy` during retirement.

New program starts remain `AlreadyStreaming`; EDID writes remain capture-active;
audio-backend reload persists the next-session choice without switching the active
backend under the old owner. For a committed scoped owner retiring through
ordinary Stop, the bounded reply reports pending until release, and the retained
owner publishes one matching release or quarantine receipt via
[lifecycle status](../adr/schema.md#ordinary-stop-retirement-additive-unreleased).
Its absence from the ordinary heartbeat is not a new lifecycle decision.
Shutdown waits for owned retirement, subject to the service's existing
process-stop deadline.

Retained teardown has one 600 ms EOS budget starting at the beginning of the
unwind. It includes dispatch, not just the wait for the program appsink. If
dispatch returns but the sink does not reach EOS in time, teardown continues to
NULL and can still report `released` after cleanup. If dispatch cannot be
confirmed by the deadline, teardown does not race it with NULL. The retirement
slot keeps the session fenced and publishes `quarantined` for an accepted Stop.
The native dispatch thread keeps its graph references but is not joined by
the runtime. A late return does not clear the fence; recovery requires a service
restart.

The normal 200 ms supervision loop polls completion with `try_lock` and
`JoinSet::try_join_next`. It performs no native destruction, join wait or preview
build. The transaction's own bounded waiter polls the same owner while holding
lifecycle serialization. An outstanding or failed retirement withholds watchdog
pings even if a config-change path already reports Idle; successful reap restores the
ordinary idle health policy. Systemd remains the sole restart authority.

## Retiring during reconnect

Previously, a committed stream could reach `stop_retiring` because its egress
worker was still inside a reconnect handshake for an unreachable peer. The Stop
deadline did not interrupt that worker. The synthetic IPC regression holds the
real egress worker in reconnect with a fake connector and drives ordinary Stop
from a second connection. Before the fix the first Stop returns
`stop_retiring`; with cancellation it returns `idle` after the candidate has
closed and egress has finished.

The session cancels reconnect at the retained handoff, separately from closing the
egress ring. Future backoffs cannot dial, and a pending SRT/SRTLA handshake wakes
and closes its unpublished socket. Reconnect uses nonblocking libsrt connect
and samples readiness every 20 ms; cancellation wakes the wait without having
to spend that interval or the 3 s (SRT) / 6 s (SRTLA) per-address handshake budget.
Candidate publication and cancellation are ordered by the same lock, which is
never held across native calls. Already-published sockets still use the existing
reaper. The initial Start handshake and the healthy EOS, ring and send-buffer
drains are unchanged.

If a replacement is already usable when Stop takes the session, its own egress
worker keeps the success for the final send. It cannot write back live state or
announce a resumed stream. The existing 150 ms ring drain does not skip a down
link while that result is in flight. The publish-wins regression holds this
interleaving at the transport boundary and checks the exact tail at a local
receiver before Stop returns Idle.

The ring drain runs after the producer stops. An empty unsent queue is final
only once the egress worker has finished applying its reconnect result:

| State at the drain check | Decision |
| --- | --- |
| Healthy link, unsent bytes | Wait for the worker to send them. |
| Healthy link, no unsent bytes | Finish the ring drain. The separate send-buffer drain still waits for peer ACKs. |
| Retained but unacknowledged bytes, reconnect pending | Wait for the result even if the unsent queue is empty. Transport acceptance is not peer delivery. |
| Replacement succeeded, result not yet applied | Keep the ring open. A rewind can turn retained bytes back into unsent work. |
| Success applied, including recovery of the original socket | Recheck the current unsent queue after any rewind. Only a replacement rewinds. |
| Cancellation or failure not yet applied | Wait for the worker to settle the result, within the same budget. |
| Cancellation or failure applied, link down, or retry window spent | Stop waiting. No usable sender or unresolved rewind remains. |
| Egress worker already exited, or ring-drain deadline elapsed | Stop waiting regardless of the backlog. The existing release fence still applies. |

The handshake budget does not bound address resolution, native setup or
native close. A synchronous connector that cannot be interrupted must return
before egress can join; the retained path stays fenced even after the Stop reply
deadline and discards any late successful connection. GStreamer/driver release,
audio or preview handback, an in-flight send, spool I/O and socket reaping can
also still delay release. A real native failure still quarantines the owner.
This is host regression and libsrt loopback evidence, not a board timing result.

## Regression coverage

`engine/tests/session_retirement.rs` and its child modules cover persistent native
NULL wedges, real resource bounds, subsequent-start rejection, preview demand,
all three timeout sites, cancellation, queued start/stop, late reap/reopen, field
destruction, stalled egress, panic and a blocked preview rearm. The latter proves
that completion polling does not move native finalization onto supervision.

Independent mutation controls:

- Discarding the retained owner on timeout restores 1/2/3 graph and 2/4/6 socket
  growth, and fails the ownership-only test with “owner was abandoned”.
- Removing only the new start guard restores `Ok(Streaming)` while the
  ownership-only test still passes: retention alone does not enforce admission.
- Unconditionally calling `leave_session` on terminal escalation admits an idle
  build while the old program graph is still held.

```sh
timeout 90s cargo nextest run -p cerastream \
  -E 'test(config_change_tests::session_retirement)' --no-capture --no-fail-fast
```

## Deliberate limits

The existing 5,000 ms teardown deadline and 65,000 ms declared transaction bound,
config-change failure vocabulary and normal stop ordering remain unchanged. Unscoped stop's
bounded egress join can still detach a stalled send; that separate trade-off is not
redefined here. Config-change retirement does not use that escape, since it cannot
honestly declare a complete release while an old worker still owns its transport.
Unbounded native start/build failures and final process destruction are not made
cancellable by this change. A permanent wedge requires service restart. No board,
release, deployment, image pin, hardware qualification or RSS-bound claim follows
from these host tests.
