<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## RK3588 COMPOSITION IS A DISTINCT SESSION MODE [EXISTS]

`change-config.composition: null` now represents an explicit disable; omission
still preserves the mode. Disable uses the existing bounded replacement and
rollback transaction, never a property write. The nullable Zod/serde contract
shipped in bindings **2026.9.8**, published 2026-09-17 from tag
`bindings-v2026.9.8`. The npm package carries no
Rust binary; device engine delivery is separate. OPi evidence and the related
pre-videorate allocation correction:
[`docs/notes/composition-lifecycle.md`](../notes/composition-lifecycle.md).

`start.composition = { secondary_input_id, layout, alpha?, rect? }` selects a two-leg
transcode graph instead of the default switching graph. Both device ids resolve
through the same `DiscoveredDevice` → `InputKind` → `SourceSpec` →
`build_capture_leg` path as ordinary capture. The primary normalizes to progressive
NV12 DMA-BUF for `sink_0`; the secondary normalizes to progressive BGRA DMA-BUF for
`sink_1`, matching the fork's asymmetric NV12-accumulator/BGRA-overlay contract.
`rgacompositor` then feeds the unchanged queue → encoder → parser → MPEG-TS mux →
appsink tail, so the preview tap and MPP direct-import decision still see native
NV12 DMA-BUF.

The mode is RK3588-only and fail-closed. `get-capabilities.features` includes
`"composition"` only when `graph::properties::preflight_element` drives a real
`rgacompositor` through NULL→READY successfully AND two distinct eligible video
device ids are present (or a composition session is already active). Eligibility
uses `capture_family_from_caps`, the same family resolver as `CaptureIntent::Auto`:
audio, capless metadata nodes and unsupported media types do not count. Presence
uses `Engine::present_devices`, shared with `list-devices`, including session-held
and idle-preview-held libuvc devices with their retained mode ladders.

The token is an offering snapshot, not a readiness or session-health verdict.
A present receiver may have no current signal; only the capture probe establishes
PLAYING with samples. An active composition retains the token when its secondary
degrades or disappears, so consumers do not clear a running configuration as
unsupported residue. Its existing degraded-input notices and bounded recovery
remain authoritative. Re-read capabilities after inventory changes; do not cache
the token as a permanent platform fact. No device is opened to test pair eligibility.
A requested session without that trial returns `cerastream.params.invalid` with
`capture_causes[].cause = "composition-unsupported"`. An unknown or duplicate
secondary id returns `"secondary-unavailable"`.

`change-config.composition` carries the complete object. On an already-composed
session, a layout/alpha-only change writes `layout` on the running element and
`alpha` on `sink_1`; it does not replace the pipeline. A changed secondary id runs
through the existing capture-leg probe/realize/rebind path. The replacement
gets Start's two-second probe budget outside the engine lock. The probe
must close before the replacement opens on the live graph. Automatic recovery
keeps its two 500 ms checks because the supervision loop handles returning
cameras in sequence.

**Replacing a live inset.** The probe does not prove the picture. Keep the
previous leg available for undo. Track buffers from the new open from
activation, but start observing selections only after the last rectangle,
layout and opacity write succeeds. Require that open's sample and the
corresponding output frame. A visible target needs nonzero blend opacity;
an explicitly hidden inset still needs its own sample. This adds at most
two seconds of picture waiting after the property writes, not a fixed delay.
On a healthy change the wait ends on the first such frame. This is not a
deadline on native driver calls, teardown or delivery to a viewer.

If the new camera disappears, fails or never supplies that picture, put the
previous link and geometry back. Report `reverted` with the cause after a
successful undo. Keep the previous pair in intent and rollback settings;
plugging the refused camera in again does not select it. A loss after install
keeps the new choice and the normal automatic return. If an original camera
also goes away, ordinary loss handling uses the survivor and waits for the
missing camera. If neither remains, use standby. A failed undo still needs
the proven recovery path, never a false `reverted`.

If the parked inset disappears during the wait, expire its last picture
on the shared pad. The main keeps moving while the replacement still has
its original opportunity to qualify. On undo, retire the lost leg instead
of relinking its queued pictures. The previous camera remains the return
target and must open afresh.

Another Apply cannot take the change claim during the wait. Stop can cut
in before install. The wait checks the verdict at most 15 ms apart without
holding the engine lock across a wait. A stopped edit cannot report Applied.
For a live undo, the next full status after `reverted` reports the running
main and live inputs, not the abandoned replacement. After launch, route
errors from the compositor and its camera legs to camera recovery, including
after rejoin. They do not by themselves end the program or suppress the
status after `applied` or `reverted`. Program EOS and terminal errors still do.

An accepted live edit updates the whole layout in the pending Start or
confirmed rollback settings. A later failed change restores that layout,
including the second camera, opacity and custom rectangle. A live edit
does not prove Start. A refused edit leaves the saved layout alone.

Layout validation checks the second camera first. If it is missing at
rollback, check the main camera against the rebuild list. For an automatic
selection, use the camera recorded in the layout, not the first listed
backup. Open a present main camera immediately in a switching session.
Its stability timer starts when it opens. If both cameras are absent,
keep the second as the return target so it can replace a backup after
the normal three-second wait. Resume still requires both cameras.

An error from the second camera can also end the layout while it opens
or before rollback is confirmed. Keep the failing camera's ID for the
single handoff within the original deadline. If both cameras report a
failure, a stale discovery entry does not make the main camera available.

A pick goes before a rejoin. Both need `sink_1`, and requesting a compositor pad
a second time returns an invalid object. So `prepare_composition_secondary` takes
the session's `InputSlot` alone (`InputSlot::pick`), where a rejoin only shares it.
A rejoin under way closes what it opened and leaves: at its next native step, or
within 20 ms while it waits for a picture. That is no failed attempt and sends no
notice, also when its camera closes so slowly that the pick gives up first
(`InputSlot::for_rejoin` remembers it). One that is stuck in a driver call holds the pick
for two seconds at most. The pick is then refused (`capture-source-unavailable`, like a
camera whose close is unconfirmed) and the stream goes on as it was.
A job planned before the pick is not begun after it (`RebindJob::wanted`), because
the change is in flight or has given the place to another camera.

Releasing `sink_1` on
secondary loss leaves the compositor on its primary-only passthrough behavior, and
the same bounded rejoin loop restores that exact leg. `sink_1` is an overlay, never
a substitute program source, so a primary loss is never covered by the secondary
INSIDE the composition graph — as of 2026-09-19 it is no longer FATAL ("A
COMPOSITION PRIMARY LOSS IS ONE FAULT" below). **Suspend continuity (2026-09-23,
host-verified):** a primary loss latches `CompositionSession::mark_down`
(unchanged since before todo 11) and the compositor genuinely stops
aggregating for the length of that latch — this is a real, visible output
freeze, not covered by any in-graph fallback. If the primary has not rejoined
within `COMPOSITION_SUSPEND_GRACE_MS` (2 s) the engine runs an internal
transition to a secondary-only switching session (`capture.suspension.kind =
composition_primary_absent`); a primary committed and stable for 3 s resumes
the configured PiP, with a 30 s dwell after three failed returns. The main camera
is the explicit `input_id` or the retained layout main for Auto.
A genuine compositor-origin refusal takes the
same down latch. **An earlier in-graph black floor design (todo 11a) that kept
the picture black-with-overlay during this window instead of freezing it was
reverted at todo 17** — its board-verification row was OWED with no board
access, and the plan's own floor decision rule requires removing an
OWED-or-failed floor; see `docs/notes/capture-leg-resilience.md` §11 for the
dated supersession record. Neither the freeze-then-suspend mechanism nor a
resume has run against a real `rgacompositor`; the host stands in with
`fallbackswitch`. See "…STANDBY, SUSPENSIONS, INTERNAL
TRANSITIONS" §3. The default no-composition path and its `fallbackswitch`
semantics are unchanged. Schema `0.14.0`; bindings
package `2026.9.3`, published 2026-09-04 from tag `bindings-v2026.9.3`.

Schema 0.23.0 additionally accepts `custom` with a validated `rect`. It pins
`sink_0` to the full output and places `sink_1` in even output pixels, including
after pad rejoin. Live moves shrink before moving and grow afterwards.
`composition-geometry` requires its own property trial as well as composition
availability. [Geometry details and host proof limits](../notes/composition-geometry.md).

