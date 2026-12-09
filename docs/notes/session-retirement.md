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
2. Egress worker completion, not a detached egress join.
3. Session field destruction, including the independent program-audio bridge's
   NULL transition and the transport destructor's native-handle reaper join.
4. Meter handback, preview-leg cleanup/rearm and saved audio backend settlement.

The retirement slot starts a 15 s deadline at custody transfer, distinct from
the 5 s Stop reply wait. The meter's stopping step, native release, capture
and preview handback, and audio backend restore run on owned threads outside
the Tokio blocking pool. An outgoing graph in Apply or capture recovery goes
into the slot before the meter step, just like an explicit Stop. Their receipts
share that deadline. Unconfirmed release quarantines the slot
and closes media admission before publication, for every cause. A send
admitted earlier can still return. There is no driver cancellation, parallel
retry or forced resource reuse. Only verified release clears the fence.

New program starts remain `AlreadyStreaming`; EDID writes remain capture-active;
audio-backend reload persists the next-session choice without switching the active
backend under the old owner. For a committed scoped owner retiring through
ordinary Stop, the bounded reply reports pending until release, and the retained
owner publishes one matching release or quarantine receipt via
[lifecycle status](../adr/schema.md#ordinary-stop-retirement-additive-unreleased).
Its absence from the ordinary heartbeat is not a new lifecycle decision.
SIGTERM retires a legacy stream through the same slot even without a prior
Stop; shutdown alone does not create Stop history. A separate signal thread
exits the process with failure if graceful shutdown has not exited within
20 s of signal receipt. It does not join a native worker or run destructors.
This is a last resort for a blocked main loop, accepted job or destructor.
An exit forced before the engine can publish an end is not a Stop receipt.

The EOS worker gets a 600 ms media flush target starting at unwind entry.
It owns both the synchronous send and every appsink probe. A responsive sink
that has not seen EOS by the target does not prevent verified NULL and normal
release. If earlier setup has used the target, there is no EOS send to wait
for. If an outstanding send or observation has no receipt by the 1,500 ms
native cutoff, the owner does not attempt NULL. The worker keeps its graph
references. A late return does not clear quarantine or replay EOS.

The September 19 ROCK 5B+ measurements behind the 600 ms flush target covered
ten H.264/H.265 sessions at 1080p30/60 and 2160p30/60, with EOS phases of
136–304 ms. That timer included dispatch in its log but bounded only the
post-dispatch observation. Later ROCK 5B+ outage measurements logged EOS
at 116–140 ms and Stop to the tail marker up to 5.954 s. Neither series
measured a loaded-device dispatch tail or an exact end-to-end release
percentile. The native EOS cutoff leaves nearly five times the historical
maximum without extending the media flush target; the slot leaves more than
twice the longest recorded Stop-to-tail interval. These are conservative
engineering margins, not a measured false-quarantine rate.

The normal 200 ms supervision loop polls completion with `try_lock` and
`JoinSet::try_join_next`. It performs no native destruction, join wait or preview
build. The transaction's own bounded waiter polls the same owner while holding
lifecycle serialization. An outstanding or failed retirement withholds watchdog
pings even if a config-change path already reports Idle; successful reap restores the
ordinary idle health policy. Systemd remains the restart authority. The slot
deadline starts after lifecycle admission, not at the instant an RPC is sent.
The same native deadline covers the initial unwind of a failed legacy Start;
a Stop targeting that launch sees quarantine if its native work never returns.
An earlier Start, Apply or capture recovery that holds lifecycle or the engine
lock can still delay admission. In particular, live capture loss can take the
engine lock before native graph edits. These are not calls the Stop retirement
owner can cancel. The SIGTERM process backstop does not depend on those locks;
it cannot publish a receipt on behalf of a blocked engine.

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

The existing 5,000 ms reply/transaction teardown wait, 65,000 ms transaction
bound and config-change failure vocabulary remain unchanged. Native work is
not cancellable just because a caller or the slot stops waiting. A quarantined
instance requires a service restart. These host tests are not a hardware or
installed-package qualification.
