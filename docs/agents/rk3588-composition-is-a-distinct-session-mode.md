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

**Replacing a live inset.** Open the new camera in the live graph beside the
running layout, unlinked, with its first picture held at its own tail. Its
format may pass, its pictures may not. Until that picture arrives nothing on
air is touched: the old inset keeps moving, and a refusal only drops the new
camera. The wait takes at most two seconds and ends at the first picture. It is
not a deadline on native driver calls or teardown. A first picture that comes a
little later, because closing a lost old camera held the wait, may still be
accepted: the camera proved that it works, and the two seconds are our patience,
not a promise.

The wait ends with `reverted` when the new camera fails, disappears, sends a
format the layout refuses or shows nothing in time, and at once when the main
camera is lost, because its recovery waits for the change to end. Losing the old
inset is an ordinary loss: the main carries on and the new camera can still take
the place. The wait checks for a Stop after every 15 ms receive slice, not at a
guaranteed interval. Another Apply is refused meanwhile. A refused camera is not selected when it is plugged in again.

The wait looks for all three cameras itself, because the supervision tick stands
still during a change and an unplugged camera may report nothing for seconds. A
camera is gone when discovery no longer lists it and its USB port is empty or has
another device. A libuvc open hides its own node, so there only the port tells.
Only a positive finding counts: busy discovery, a failed read of the USB unit or a
row that misses the model ID tells nothing. The check before a camera is opened stays strict:
there, a unit that cannot be verified is refused.

Then swap in one step. Unlink the old camera under `inner`, so its own loss
either came first or leaves the pad alone. Link the new one, write the layout and
install it. Release its pictures only after that. A refused link or write gives the
old camera its pad back, and from then on its loss frees that pad again, also while
the refused camera is still closing. A failed undo still needs the proven recovery
path, never a false `reverted`.

The first picture settles the choice. A camera lost after it, even before it was
composed, counts as applied and then as an ordinary loss: the change stands and
the camera is the return target. Viewers can miss that camera for the one or two
pictures after the swap.

Attribute an error by the open that raised it, not by its pad or ID. A camera can
come back under the ID of the one it replaced. Every error of a camera in the
running or restored layout counts. Ignore only a late one from the open that the
last inset change closed. An error of any other open that is not on air is reported
and takes no camera off.

Until a launch has proved itself, a camera error ends that graph and a rollback
hands over to the other camera. After that, an error of a layout's camera or
compositor goes to camera recovery. It does not end the program or suppress the
status after `applied` or `reverted`. Program EOS and other errors still do.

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
the same bounded rejoin loop restores that exact leg.

**A lost primary is covered in the same graph (2026-12-30, host tests and two ROCK 5B+
recordings of 2026-12-31: three losses and two returns, each on the next picture).** With
`inset-alone`, `rgacompositor` fills the picture with `sink_1` while `sink_0` has no
picture, or opacity 0. The engine looks for that property by name when it builds the
layout, never by version. On a loss it releases `sink_0` and closes the camera
(`capture_rebind/cover.rs`). Nothing else changes: the inset is not opened again, and
sound, encoder and connection go on. This needs an inset that sends pictures right
then and is not transparent. The primary comes back behind the inset, with opacity 0
set before it is linked. It is shown after 3 s of its own pictures without a pause.
Repeats do not count, nor does anything more than a second old. If the inset is lost
too, a primary that sends behind it takes over at once. Otherwise the black graph
below follows without the 2 s. A loss that only discovery tells of comes up to
200 ms later, and later still while another camera is being opened.

**Suspend continuity (2026-09-23, host-verified)** is the way for everything else: an
older compositor, a compositor error, an inset that had stopped or is transparent.
That latches `CompositionSession::mark_down`, and no picture goes out for the length of
that latch. If the primary has not rejoined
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

