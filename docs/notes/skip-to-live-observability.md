# Skip-to-live: expose the existing session counter

## Decision

This is a diagnostics improvement, not a repair of ADR-0009's recovery cells.
PR #189's conclusion stands: none of the three reported numeric failures requires
a functional change. Its exact journal query remains valid for released engines.

`CatchUpRing` already increments `RingStats::skip_to_live` under the mutex that
commits a whole-backlog age discard. There is no new atomic, duplicate counter,
polling loop, recovery action, or log message. `Session::active_encode` projects
that existing snapshot onto `status.active_encode.skip_to_live`.

The benefit over counting journal lines is specific: a later heartbeat reports
the complete current-session total even if a client missed earlier heartbeats or
the journal rotated/suppressed events. An exact per-event timeline still requires
the journal. A session destroyed before the next observation cannot be recovered
from this metric; this is neither durable history nor a reliable event-delivery bus.

PR #185's encoder counters cannot substitute for it. They count MPP context restarts
and kernel-attributed errors. A healthy encoder can keep producing while egress
abandons expired content; a restart can happen with no egress discard at all.

## Contract

- **Unit:** one successful age-based discard decision, however many chunks it drops.
  An empty ring, an already-sent backlog or an age at/below the window is not a skip.
- **Excluded:** producer capacity evictions, disk-spool drops, reconnect attempts,
  and receiver losses. One outage can cause several skips; a skip can happen before
  the link recovers. Multiplying the count by the window is not lost media duration.
- **Lifetime:** the ring/session. Reconnect does not reset it. Stop/start and a
  config change that replaces the session do. It is not process- or boot-cumulative.
- **Presence:** every session with this emitter, including software and passthrough,
  reports `Some(count)`. Legacy emitters and bare state-only events omit it. Absence
  is unknown, not zero. Zero is not an assertion of healthy or loss-free delivery.
- **Cadence:** each session-derived `active_encode` snapshot, including the existing
  two-second heartbeat. No requirement to observe every intermediate value.
- **Concurrency:** read through the existing ring mutex. Ring operations never
  acquire the engine mutex while holding it; no transport call runs under this lock.
  The counter and discard remain one transaction rather than two atomics that drift.
- **Compatibility:** optional serde/Zod field on the unpublished schema `0.20.0`,
  bindings `2026.9.10` prepared by PR #185. Registry version `2026.9.10` returned
  404 during this work; latest was `2026.9.9`. Publish the new bindings before a
  consumer needs the field; older bindings safely strip it. No publishing here.

To measure one outage, record a pre-cut and post-recovery count from the **same
session**, retaining lifecycle coverage. Missing either count means unknown, not
zero; a reconnect of the IPC client does not prove the engine session survived.
`status.seq` is not a session identifier. The existing `list-switch-targets`
`session_id` can corroborate identity across a client gap. A newly joined client
can read the current session total, but cannot assign that entire total to a cut
it did not observe. Status fields are observations, not receiver delivery receipts.

## Verification

The host tests drive the real `CatchUpRing`, session reporting and heartbeat,
plus serde/Zod boundaries. The end-to-end `cerastream::skip_to_live` test starts
the actual engine and an SRT receiver, checks an explicit zero over its Unix
control socket, removes the receiver until a positive count arrives, then restores
the receiver and requires media to resume without an engine restart. It shares
nextest's serial integration group with other real-engine tests, without retries.

The tests distinguish repeated successful discards from repeated polling, the
exact age boundary, capacity eviction from skipping, encoder-health absence from
transport telemetry, and a replacement session from a reconnect. Child processes
are owned by test guards so a failed assertion cannot strand them.

This does not establish a Rock throughput/latency bound, receiver playout quality,
or any previously unqualified ADR cell. Hardware evidence, if collected, must be
reported separately from the host proof.
