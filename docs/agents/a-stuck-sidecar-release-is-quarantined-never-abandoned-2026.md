<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## A STUCK SIDECAR RELEASE IS QUARANTINED, NEVER ABANDONED (2026-09-21) [EXISTS]

Board evidence (task-35 follow-up, Rock 5B+, `2026-09-20/21`): a capture node
stuck permanently in an error state — the trigger was a WirePlumber-published
HDMI-RX node with no signal, fixed separately at the image layer — made the
always-on meter leak ONE WHOLE PIPELINE (GStreamer streaming thread, PipeWire
stream/node, ~8-9 fds) every ~30 s, forever. `MeterSidecarPipeline::Drop` drives
its NULL transition on a scratch thread with a bounded [`RELEASE_TIMEOUT`]
(1500 ms); on timeout that thread keeps running — still holding a clone of the
`gst::Pipeline` — for as long as the transition takes, which for a
permanently-errored node is never. `engine::audio_meter::AudioMeter::reconcile`
retired its current sidecar by directly overwriting or clearing `self.live`
(`self.live = None`), so every retirement of an unreleased sidecar abandoned
it to that background thread instead of tracking it. 17 stuck
`meter_alsasrc:s` threads, all in `futex_do_wait`, were the board proof.

**The mechanism is general, not HDMI-RX- or PipeWire-specific.** ANY
permanently-errored capture node the always-on meter targets reproduces it —
a wedged USB mic, a card that enumerates but cannot start, on any backend.

Two changes close it, matching the fix's own two-shape brief:

- **Quarantine, not abandonment** (`crates/cerastream-core/src/preview/meter_sidecar.rs`).
  [`MeterSidecar::poll_release`] resumes (or starts) a release with a
  ZERO-duration wait — genuinely non-blocking, unlike `close()`'s bounded
  1500 ms wait, which a caller polling every tick cannot afford.
  `crates/cerastream/src/engine/audio_meter/quarantine.rs`'s
  `AudioMeter::retire_live`/`retire_sidecar` is the SINGLE path every
  `self.live` retirement now goes through: a release that completes on the
  spot costs nothing (the pipeline is already at NULL); one that has not is
  QUARANTINED — retained, never dropped — and polled to completion on every
  later tick (`poll_quarantine`). `AudioMeter::target_blocked` refuses to open
  a fresh sidecar for a target whose own quarantined release is still
  outstanding, which is the hard bound: at most ONE pipeline outstanding per
  target, ever, rather than one more every ~30 s cycle.
- **A consecutive-failure backoff** (same module): a target that fails to
  release cleanly `MAX_CONSECUTIVE_RELEASE_FAILURES` (3) times in a row is
  refused a fresh sidecar for `RELEASE_BACKOFF_WINDOW` (5 min) — a target that
  keeps *eventually* releasing (never permanently wedged, just slow) still
  stops being retried every reconcile cycle, not only a target whose release
  hangs forever. The count and the pause end when the target leaves the list and
  when the operator picks another source: a paused pick would stop the whole meter.
  `retire_live` does not wait for a release, and no real one is finished when first
  polled, so it counts only a microphone that has parked or gone silent. One it closes
  while it works is not counted, and its count ends: with nothing picked, plugging a
  preferred microphone in and out closes the other one each time.

Reproduced host-side (no board) with a fake sidecar whose release never
completes: `an_unreleasable_capture_node_costs_a_bounded_number_of_pipelines_not_one_per_retry`
(`engine/audio_meter.rs`) drives 300 reconcile ticks — five of the original
~30 s abandon cycles — and asserts exactly ONE sidecar is ever opened and NONE
is ever dropped with its release outstanding. Mutation-verified: reverting
`retire_sidecar` to the pre-fix bare drop turns it RED with `opened.len() ==
5`, one per cycle, growing — the exact unbounded-growth signature the board
evidence recorded. `a_target_with_a_release_failure_streak_backs_off_and_later_recovers`
covers the backoff independently (a sidecar whose release always eventually
succeeds, so quarantine alone cannot explain the bound).

**Two pre-existing tests changed their expected `close()` call counts, not
their assertions' meaning.** `retained_pipewire_meter_recovers_delivery_and_still_releases_on_removal`
and `unchanged_silent_pipewire_meter_stays_open_over_twenty_cooldowns` both
drive a PipeWire recovery-retry cycle whose OLD raw-drop retirement never
called `close()` at all — itself a symptom of the bug this fix removes. Both
now count one MORE `close()` than before, from the SAME retry now correctly
attempting a release before deciding whether to abandon it; the properties
each test actually pins (device released on removal; an unchanged candidate
stays open across cooldowns) are unchanged.

**A second, real instance of the identical anti-pattern exists in the idle
PREVIEW pipeline** (`crates/cerastream/src/engine/preview_leg.rs`
`SharedPreviewLeg::enter_session` / `release_vanished_idle`,
`crates/cerastream-core/src/preview/idle/live.rs::IdlePreviewPipeline`,
"Idle-preview cleanup owns its worker (C3)" above). Its `Drop` retains and
resumes the SAME worker across timeout retries — the correct half of the
pattern — but is itself DOCUMENTED to detach that worker if a caller's final
retry (Drop's own 3 s attempt) also times out, and BOTH `preview_leg.rs` call
sites drop the whole `IdlePreviewPipeline` wrapper the instant `stop_bounded`
returns `false`, exactly the abandon this section's fix removes from the
meter. It is NOT fixed here: unlike the meter's `AudioMeter::tick`, there is
no existing periodic poll loop to hook a quarantine into,
`SharedPreviewLegState` is a mutex-guarded struct reached from several call
sites rather than one coordinator, and `enter_session`'s FAIL-CLOSED contract
(Todo 10 item 6) has to be preserved exactly — this is a real fix, not a
small/same-shape one, in a different subsystem. Filed as a follow-up finding,
not scope-crept into this change.

**Follow-up resolved (2026-09-21):** the idle-preview director now retains one
unresolved graph and fences all rebuilds and handoffs until successful release.
The existing `preview_idle_vanish_tick` is a usable periodic reaper; the earlier
"no existing periodic poll loop" rationale above was too broad. The mutex owns
the fence before any bounded waiter unlocks, and repeated `enter_session` calls
still fail closed. Real GStreamer wedged-task/socket tests reproduced linear
growth and an additional second-start fail-open bug before the fix. This is
host fault-injection evidence, not proof that the meter's errored PipeWire node
also affects video preview. Full scope, recovery and remaining native-call limits:
[`idle-preview-cleanup.md`](../notes/idle-preview-cleanup.md#director-quarantine-2026-09-21).

