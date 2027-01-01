<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## CAPTURE LOSS NEVER STOPS THE PICTURE: STANDBY, SUSPENSIONS, INTERNAL TRANSITIONS [EXISTS — host-verified; board rows per todo 17, all 16 OWED, no board access this execution]

Before this work the engine had one honest answer for "the last camera is gone
mid-stream" and it was the wrong one for a broadcast: `Surface` the raw
GStreamer error, leave teardown to the supervisor, and let the operator watch the
service restart into Idle (or, worse, watch a colour-bars pattern nobody asked
for). Composition had a second wrong answer, zero output for the length of a
cable swap. Passthrough had a third, a typed session error and a dead stream.
And every one of those was reachable on a shipped board, because a rebind
budget of five probes was spent inside 1 to 3.5 s of cable-out time and then the
device was degraded for the rest of the session.

The operator-visible contract is now one sentence: **an operator start with zero
playable cameras still fails typed; a mid-stream loss of every real camera keeps
the SRT stream alive on a black frame, keeps every lost camera rejoinable, and
ends the moment any real camera returns.** Everything below is mechanism in
service of that sentence. Policy record:
[`capture-leg-resilience.md` §9 to §12](../notes/capture-leg-resilience.md#9-standby--the-last-camera-never-stops-the-picture).
Wire contract: schema `0.21.0`, carried by bindings `2026.9.11` (published 2026-09-23).

A settings change is mid-stream too. `change-config` and its single rollback rebuild
a stream already on air, so their camera decisions follow the internal
transition's (`Engine::camera_origin`, keyed on the shared `change_in_flight`
claim): a pick the stream already had is never refused there, the ranked backup or else black
standby carries the stream, and the pick waits in `degraded_inputs` until its own
leg delivers a picture, then takes the program back after the dwell. Only a fresh
Start, or a change to a camera the operator has not picked, refuses an unavailable
explicit pick, even beside a playable twin; that change rolls back, and its rollback
restores the stream it replaced without refusing that stream's camera: the proven
graph, with the operator's current pick back on the program even after a live switch
away from the camera the settings were proven on, and that pick kept (while camera
recovery is pending, the backup on air stays). A trial that starts without
a camera where the old program showed one fails with `no_camera` and rolls
back. If the last selected camera drops and the trial carries black instead,
keep that graph [live but unconfirmed](picture.md). Black cannot prove new
settings. Rollback can restore the old settings on black.
Every live rebuild, a change that picks another camera included, also
carries the cameras the replaced stream had lost: one discovery does not list waits
unopened under its remembered identity and rejoins like any other
(`Engine::split_lost`). With every camera lost and the program already black, a
settings change is refused before teardown, so the camera rejoins at the settings it
had. A composition hands over its lost cameras to its stand-in stream
(section 3).

### 1. Standby: a black leg that is always there and never selectable

`build_transcode_session` always builds a third passive leg beside `a`/`b`
(`engine/build.rs::add_synthetic_legs`, `STANDBY_LEG_ID = "standby"`). It is
black, goes through the same `pipeline::build_leg` path the synthetic legs use
(so it inherits their pipeline-clock timestamping and explicit `bt709`), and is
invisible from every operator surface: `session_switch.rs::switchable_leg`
refuses it before any pad check, `rank_failover_candidates` orders it behind
every real camera, and it never counts as a live capture leg. Composition builds
no standby leg (its own primary-loss recovery is §3 below); passthrough has no
`legs` at all, so standby is structurally unreachable there until the
passthrough suspend turns the session into a transcode one.

`capture_resilience/loss_policy.rs::plan_capture_loss` is the ONE pure
classifier for every mid-stream trigger, bus error, registry vanish and HDMI-RX
`SOURCE_CHANGE` alike: an attributed leg with another real camera live is
`Degrade` (unchanged); the LAST live real camera is `Standby`; an already
degraded leg is `AlreadyDegraded`; an unattributable or foreign error is still
`Surface`. `Session::enter_standby` is the single writer: degrade the leg (it
stays in `degraded_inputs`, so it stays rejoinable), switch to the standby leg
through the same pad-plus-FSM admission every automatic selection uses, record
`standby_since`, publish exactly ONE `capture_video_error` notice. Status reports
`capture.state = standby`, `standby_since_ms`, no `active_source`.

On standby entry, `bitrate_bounds.rs` saves the live pair and sets both controller
bounds to the greater of the session minimum and `STANDBY_BITRATE_FLOOR_KBPS`
(300 kbps). A 500 to 3,000 kbps session uses 500 for both, not a measured network rate.
`reload-config` updates the saved pair. Leaving standby, including via `switch-input`,
restores the latest pair. A rejoining camera replaces black immediately: there is
no other real picture to disturb, so the dwell in §2 does not apply.

An SRT network input uses the same standby leg and floor, but is judged by its decoded
frames and rebuilt in place: [When an SRT publisher leaves](../notes/rtmp-srt-pull.md#when-an-srt-publisher-leaves-exists-host-verified-not-yet-run-on-a-board).

### 2. Recovery lanes: five fast probes, then a slow lane for the whole session

`REBIND_ATTEMPT_BUDGET` (5) is now only the FAST lane of a per-device
`RecoveryLane` (`capture_resilience/recovery_lanes.rs`, keyed on stable identity
in `CaptureRebindCtx.lanes`). The fifth failure schedules a slow probe 2 s out;
later failures walk `SLOW_LANE_BACKOFF_MS = [2000, 4000, 8000, 16000, 30000]`
and repeat at 30 s. Nothing is abandoned for the session any more.

Three rules keep the slow lane from becoming a livelock, and each is a test:

- **Only a genuine plug-in resets a lane.** That is an ABSENT→PRESENT registry
  edge, or another USB device number at the camera's port (`CaptureRebindCtx.attached`),
  which also shows a replug that was too short to be seen. Our own closes do not change
  that number, but a camera that fails our try can come back with a new one, so within
  the window below it waits until that is over. A twin's new number is not this
  camera's. The edge's diff runs
  against the RAW committed registry (`previous_present`, seeded from the start
  routes), deliberately NOT the libuvc held-device union; otherwise the first
  normal tick reads as a hotplug and refills an exhausted lane.
- **Our own release is not a replug.** `libuvch264src` detaches `uvcvideo` and
  the node returns when WE let go (see "LIBUVC-HELD DEVICES"), so an add within
  `SELF_CAUSED_ADD_WINDOW_MS` (3000) of our own leg teardown OR our own
  throwaway pre-flight probe's release is ignored. `last_self_release` is
  recorded at both sites. Fake-clock proof: a self-caused remove/re-add cycle
  repeating every slow interval produced exactly 10 probes in 60 simulated
  seconds; the budget never refilled on our own churn.
- **Rejoins dedupe on the present device** (`dedupe_rejoins`) and on the lost one
  (`plan_rejoins`: one job per lost camera, itself before its number; a number that
  another lost camera returned on is given up first, `set_aside_taken`), and a renumbered
  route stays in `degraded_inputs` through its probe, cleared only on a
  successful commit. Clearing it first meant a failed probe could never be
  planned again.

The operator's intended camera is re-promoted only after `REPROMOTE_DWELL_MS`
(3000) of continuous stability since commit while another real camera carries
the picture; a further degrade restarts the dwell. Wired into the existing
three-phase tick (snapshot under `inner`, probe unlocked, commit under a
session-generation check, F6); the `test_clock` seam is
`Option<Arc<dyn Fn() -> Instant>>`, `None` in production.

### 3. Internal transitions: the engine replaces its own session, under the operator's lock, on the operator's intent

Three losses cannot always be answered inside the running graph: a composition primary,
a passthrough source, and (opt-in) a backup whose real mode is far below the
session's. `engine/internal_transition.rs` is a second transaction type beside
`change-config`, and the relationship between the two is the whole design:

- **Same claim, same lock.** It takes the same `change_in_flight` flag and the
  same `lifecycle` mutex `start`/`stop`/`change-config` hold, so a `stop` queues
  behind it and nothing else can run a transaction concurrently. The supervision
  loop spawns it only after the rebind tick, and only when no operator change is
  in flight and no retained retirement is outstanding; a `transition_scheduled`
  flag dedupes a tick's spawn against a task that has not yet claimed.
- **Intent is not projection.** `engine/intent.rs::IntentState` keeps
  `intended` (what the operator asked for, written ONLY by operator
  transactions) apart from `current_params` (what is running, which an internal
  transition may reduce). A reverted operator change leaves `intended`
  untouched; an applied change that still runs a reduced projection sets
  `projection_diverged` so the NEXT delta merges onto intent, not onto the
  projection. Internal starts never write the persisted idle-preview geometry.
  The stand-in or resumed layout can supply the first rollback proof or
  replace an older one. While a single camera covers a layout, keep the
  [picture check](picture.md) active across cuts. The next camera must
  prove its own pictures before an edit can retire that graph. Apply
  can wait one gate window for that cut, even on exit from black. An open
  camera, black and frames from the previous selection cannot do that.
  A single shot never proves the pair.
- **One attempt and one fallback.** Retire the outgoing session and await
  `start_locked` and its outcome gate without racing a half-built graph
  against a timeout. On failure, retire the candidate first. Prefer the surviving layout member, prior transcode cover or original
  output after a failed adaptation. If that fails, retire it before using
  the remaining time for a device-free selector with rejoin routes. A
  failed inset undo may rebuild only a proven matching pair. Keep a live
  unconfirmed trial for recovery, never as the base of the next edit. If the fallback fails, retire it, restore
  the audio backend and publish one Idle and a typed `capture_video_error`.
- **Cancellation is a phase-boundary check.** `stop`/`shutdown` set
  `transition_cancel` BEFORE waiting on `lifecycle`; the task reads it only
  between teardown, start and gate, never inside a poll loop. `inner` is never
  held across an `.await`.
- **Never `config-change`.** It publishes capture `transition` status
  (`suspend`/`resume`/`adapt`/`restore`/`safe_harbor`) and nothing on the
  `config-change` topic; `Event::ConfigChange` is constructed nowhere in the
  file. `INTERNAL_TRANSITION_WORST_CASE_BOUND_MS = 65_000` (three 5 s teardowns
  plus two 25 s start-and-gate sequences) is asserted equal to the
  `change-config` bound and the IPC constant.

The three producers:

Before teardown, compare the event that earned the queued work with the
current graph. A layout suspension needs the same primary loss, passthrough
suspension the same latched source failure, and quality adaptation the
same automatic cut to a working backup. A layout return needs both original
opens. Passthrough and rate returns need the same returning open. A second
loss or a new open invalidates the old wait, even under the same camera ID.
Discarding a request does not spend a return attempt or start slow retry.
The new open earns its own dwell. Recovery from safe harbor still requires
the corresponding suspension, not a new quality cut.

- **Composition** (`capture_rebind.rs::fault_composition` + `composition_suspend.rs`).
  A primary that is lost itself is covered in its own graph if the compositor has
  `inset-alone` and the inset sends pictures
  ([rules](rk3588-composition-is-a-distinct-session-mode.md)). The state is the same
  as below: `suspension.kind = composition_primary_absent`, the inset is active and
  the one `switch-input` target. A Switch then swaps the roles, and the return takes
  one new graph. Picking the same camera once more changes nothing: in this graph the
  other one could not be picked, so the pair stays wanted. Any settings change takes one
  new graph too, and a refused one goes back to the inset alone. Without that property, and for a compositor-origin
  refusal, the loss latches `CompositionSession::mark_down`, and
  the picture stands still for the length of that latch. (An in-graph black
  floor that kept `sink_0` fed and avoided this freeze was reverted at todo 17:
  its board-verification row, R-F, was OWED with no board access in this
  execution, and the plan's own floor decision rule requires removing an
  OWED-or-failed floor.) After `COMPOSITION_SUSPEND_GRACE_MS` (2000)
  without a rejoin the tick requests `Suspend`: a switching transcode session on
  the secondary alone, full-frame, `suspension.kind = composition_primary_absent`.
  The stand-in starts with the lost cameras degraded and never opens a lost
  primary itself: only a rejoin times its return and moves the stored layout to
  a new number. If a rollback finds only the inset missing, the primary opens
  normally and the inset rejoins.
  The secondary covers in its own best mode, not in the format of the primary.
  `StartParams::format_owner` holds the stable identity of the camera that
  `input_mode` and `pipeline` were chosen for, and `resolve_input_kind_in_mode`
  ignores them for any other camera. Start and `change-config` set the owner,
  `switch-input` keeps it. It never crosses the wire. Without one, as with an
  automatic source, the format applies as before.
  If the stand-in is refused, the same settings run once more with no camera
  open (`Rebuild::device_free`). That black graph keeps every place, asks for no
  other stand-in, and each camera's own rejoin tries it again on the slow lane.
  A passthrough stand-in does the same. `automatic change refused:` logs each
  distinct reason once.
  A third camera that gets the lost primary's number takes its place, by design: the
  layout resumes with it, and the old primary, back under another number, stays off air
  ([§10](../notes/capture-leg-resilience.md#dedupe-and-re-promotion-dwell)).
  Either eligible member replaces a spare after 3000 ms. If the main is
  serving, report the missing inset as degraded with its cause or
  `secondary-unavailable`, not `composition_primary_absent`. Keep the pair
  pending. `Resume` needs both cameras ready for their roles.
  Count `RESUME_STABLE_DWELL_MS` (3000 ms) from the later
  commitment. A return through black requests another suspension and
  counts toward `MAX_RESUME_ATTEMPTS` (3). At the threshold, send one notice
  and require 30 stable seconds before another return. Resume uses the named main camera or the retained
  main place for Auto. A program resize keeps the ordered pair. Picking the
  inset as main during the wait swaps roles. After `switch-input` the new main
  opens like an inset, in its own best mode, because what is set was chosen for
  the other camera. So does any other camera that `format_owner` does not name, as a
  new one on the lost primary's number. For its return that open counts in full
  (`Session::leads_as_it_is`), so the layout resumes with it each time. The owner is
  asked for exactly what is set, and only stands in if it cannot send that. A pick by
  `change-config` asks for exactly what is set too.
  Losing only the secondary degrades it alone and reports `degraded` (a matrix finding; it reported `normal`).
- **Passthrough** (`passthrough_suspend.rs`). Source elements carry
  `passthrough:<input_id>:<n>` names (mux and appsink do not), so a failure is
  attributable; `bus_error.rs` now routes the non-composition arm with the real
  session shape and active id, which is what made `PassthroughSourceLost`
  reachable. `Suspend`'s projection keeps codec, geometry, rate, audio and
  transport, sets `video_passthrough` off, and materializes the real input id if
  the operator chose Auto; that start's zero-playable path admits the standby leg
  (`StartOrigin::Internal`). Discovery does not list the lost camera, so that
  session takes it from the camera record (`Inner::suspended_pick`): it starts out degraded,
  unopened, and the ordinary rejoin returns it, on another port or under another
  number too. Meanwhile the program is on the ranked backup camera, else on
  standby. The SAME input committed and stable for the dwell
  requests `Resume` with the original policy; a resume is judged on the REALIZED
  mode after `start_locked` and before the outcome gate, so an Auto request that
  resolves to transcode is a successful start but a FAILED resume, like a
  force-mode GOP refusal. Three failed resumes, one notice, session stays
  suspended. A settings change that the lost camera can still pass through does not end
  the wait, whatever sizes the backup has. Layout recovery is separate:
  `small_backup.rs` keeps the pair even when the cover supports the new size.
  An active healthy passthrough reports `capture.state = normal` with
  its input id (a matrix finding; it reported no block).
- **Adapt/Restore** (`rate_adapt.rs`, opt-in via `failover_rate_policy = adapt`;
  §4 below).

### 4. Backup source modes, ranked failover, retime reporting, and the opt-in adapt policy

`capture/source_mode.rs::resolve_source_mode` is the pure ceiling first written
for the composition secondary ("THE SECONDARY'S SESSION RATE IS A CEILING, NOT A
PIN"), now applied by `CaptureLegBuild::per_device` to EVERY non-selected capture
leg at start and at rejoin: highest advertised rate at a chosen geometry, highest
geometry no larger than the session's; `Native`/`Retimed`/`Rescaled`/
`RetimedRescaled`/`Unusable`. Fresh Start retains the selected camera's mode checks.
A resolution without a rate limits a backup too, and one with none of the preset sizes
opens at its own, as a picked one does. One with only larger or faster modes opens at the
nearest (`best_own_mode`): a working camera that can stand in is used.

For [live program output](capability-contract.md#live-program-output),
`CaptureLegBuild::for_output` lets the serving camera use its own mode too.
Recompute it on rejoin from the returning attachment. A size or rate missing
from every camera is not by itself a reason to roll back. Keep the working
cover until loss, a manual pick or normal automatic return after dwell.

`Session::select_failover_leg` replaces `legs.first()`: `rank_failover_candidates`
orders real capture legs by operator intent, then `Native`, then descending
source fps, then discovery order; synthetic and network are EXCLUDED while any
real camera remains; the fallback tier is `STANDBY_LEG_ID`, never `a`/`b`.

`retime_watch.rs` reads the active leg's `videorate` `in`/`out`/`drop`/
`duplicate` with the same checked read `encoder_health.rs` uses (name, `u64`,
READABLE; any missing counter makes the whole sample absent), inside
`liveness_status_tick`'s existing `inner` lock. Status carries `active_source
{input_id, width, height, framerate, retimed, rescaled}` and `retime`; switch
targets carry `source_width/height/framerate`. Absent means unknown, never
native.

`failover_rate_policy` defaults to `retime`: the backup stays on
`videorate`/scaling and nothing rebuilds. `adapt` is opt-in: an AUTOMATICALLY
selected backup (the successful automatic pad-actuation site in
`capture_rebind.rs` records `(id, Instant)`; an operator `switch-input` writes
the camera the stream goes back to and never that record, so a manual switch is NEVER
eligible) of a retimed/rescaled class, within the operator's ceilings, held for
`ADAPT_DWELL_MS` (5000), requests `Adapt` at its real mode with
`suspension.kind = rate_adapted`. The adapted session waits for the missing camera,
which has kept its place in the camera record (`StreamCameras`), so its return
can be seen. A stable 3 s return of an eligible camera requests `Restore`
with the accepted settings, three bounded attempts. `reload-config` changes the policy at once,
including idle. Selecting `retime` withdraws a queued quality `Adapt`, including
one waiting for teardown admission. An `Adapt` already admitted to teardown runs
normally. This withdrawal does not remove `Restore`, `SafeHarbor`, or the
one-shot backup recovery already queued after a failed `Restore`. Keep Output
allows that recovery even before the tick, without a new rate change.
`change-config` merges onto intent. Composition reports the
policy and never adapts. Both `capture-standby` and `failover-rate-policy` are
now emitted by `advertised_features`.

### What the 29-row matrix found, and the verification boundary

`engine/tests/capture_failover_matrix.rs` drives every path above through a
real `fallbackswitch` graph with a production `appsink` and asserts, at each
checkpoint, the ordered capture state, an ADVANCING frame counter, the active
id, the degraded roster, watchdog health and the absence of `config-change`
(the drain fails on `broadcast::Lagged`, because a "never published" assertion
over a tokio broadcast that skips lagged events passes vacuously). It is
serialized in `serial-integration` with zero retries. It found three real
cross-todo bugs, all fixed at their owners: secondary-only composition reported
`normal`; a primary-leg bus error bypassed the (then-shipped) floor and latched
the compositor down; an active passthrough emitted no capture block. `git diff`
against the pre-effort `tests/config_change.rs` is empty: the operator
transaction's suite is byte-unchanged.

**Host verification of the original matrix only.** 869 tests in the crate (871 before todo 17's
floor removal — two floor-specific tests were deleted outright, their feature
no longer existing; one composition-status test was kept and rewritten against
the primary-down latch instead), workspace clippy `-D warnings` clean, three
files above the 750-line WARN and none above the 1000 FAIL. **Board-verified:
none of it.** No RK3588 was reachable at any point in this execution
(`CERALIVE_BOARD_ENV_DIR` unset; no board contacted, locked or modified). Todo
17 ran with a structural, not transient, absence of board access: all 16 board
rows (R-A through R-H × Rock/OPi) are recorded OWED. Per the plan's own FLOOR
DECISION RULE ("if R-F is FAIL … OR R-F is OWED … revert ONLY the floor
commit"), R-F's OWED status triggered a revert of the in-graph black
composition floor (todo 11a) and its later fixes; composition primary-loss
recovery now rests solely on the suspend/resume internal transition, and the
composition matrix rows above were updated to match — a primary loss is a
genuine, unmasked output freeze until suspend completes, not a floor-masked
continuity. Specifically still not proven: a real USB or HDMI loss on a live
SRT session with receiver-side continuity and black-frame luma (R-B/R-C); any
row against a real `rgacompositor` (`rgaconvert` and `rgacompositor` are absent
on the host, so the matrix's compositor is, and remains, a `fallbackswitch`
stand-in); a real USB camera in the passthrough rows (the source is
host-encoded H.264); the retime/adapt/restore rows on a 59.94 HDMI session with
a 30 fps BRIO (R-D/R-E); operator stop during standby (R-G); and a flapping
`authorized` toggle (R-H).
