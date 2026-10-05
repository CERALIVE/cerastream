<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## P0/P1 ARCHITECTURE-REVIEW FIXES (2026-08-28) [EXISTS]

The seven P1 findings in
[`docs/notes/quality-findings.md`](../notes/quality-findings.md) are fixed, one
commit each. There were no P0s; the two P2 rows stay open as recorded notes. Six
of the seven change a contract a future change can silently break, so they are
summarized here rather than only in the register.

| # | What changed | The rule it establishes |
|---|---|---|
| F1 | A session-local PRODUCTION counter at the appsink-to-ring boundary now drives the config-change frame leg and `active_encode.frames_emitted`; `GateSample` carries `frames` **and** `egress_frames`. | Production and delivery are two numbers. `FrameLiveness` is the ADR-0009 egress/watchdog signal ONLY — reading it as production made an all-links-down start look like a bad capture configuration. |
| F2 | `engine::bitrate_bounds` resolves the complete `(min,max)` pair before mutating the session, and publishes it to the 20 ms loop as ONE `AtomicU64`. | A partial bitrate update is judged on the pair it would LEAVE IN FORCE, never on the numbers it happens to carry; both bounds are live, so a min-only reload reaches the running balancer. |
| F3 | `engine::audio_meter::mode::MeterMode` derives the ADR-0007 §7 row from `resolve_audio_plan`, and every lease-lifecycle call consults it. | `none`/silence takes NO lease, holds no reservation, never owns the meter, and its program-tail samples are suppressed. Only device and embedded rows meter. |
| F4 | `MeterSidecarPipeline` has an explicit `SidecarState` (`Closed`/`Open`/`ReleaseInFlight(rx)`), and `realize_open` refuses a failed open with `GraphError::NotPlaying`. | A timed-out release RETAINS its receiver and is resumed, never restarted — one effect owner per pipeline. A sidecar whose device never opened is refused at the factory, so it cannot be declared a confirmed owner. |
| F5 | An IPC connection's dispatch is started (`begin_request`) and polled by its OWN `select!` arm (`drive_inflight`), completed on the loop (`finish_request`). | Events keep flowing during a long RPC. Still exactly ONE dispatch per connection — the inbound arm is guarded on it — so replies stay in request order from the single writer. |
| F6 | `capture_rebind_tick` is three phases: decide + snapshot under the lock, probe/realize unlocked, commit under a reacquired lock gated on `session_id`. | The engine mutex is never held across a bounded GStreamer probe. A leg realized for a session a `stop`/`change-config` has since replaced is torn back out, not spliced into the live one. |

The seventh (F7) is a strengthening of an existing anti-pattern rather than a new
contract: capture realization and the capture pre-flight probe now apply
properties through `graph::properties::apply_properties` like every other
realizer, so a plugin drift on a capture leg is a typed leg-build failure instead
of a daemon abort.

**Retroactive reload linearizability note (2026-08-29):** PR #129
([`c14afb4`](https://github.com/CERALIVE/cerastream/commit/c14afb49c3a38514faeaf87f618299010fdd9e33))
changed `reload-config` bitrate updates so bounds resolution and commit hold the
same `inner` guard. Before that change, validation read a snapshot under a
short-lived guard and mutation happened after it was released; concurrent
partial reloads could therefore compose against stale state and lose an omitted
bound. The single guard makes each update linearizable while preserving the
complete-pair validation rule above. This note backfills the owning contract
documentation omitted from that implementation PR.

None of these was closed on hardware. All seven are proven against fakes and
injected seams on a dev host — the same basis the findings were derived from —
and the standing board drills are unaffected and still owed.

