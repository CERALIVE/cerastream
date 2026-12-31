# Program picture and rollback authority [EXISTS, host only]

`engine/launch_watch.rs` owns one graph. The parent reaches READY, then only
`fallbackswitch` crosses its PAUSED reset. Check the exact linked manual pad
before PLAYING. Until the choice is proved, the switch source admits only
buffers stamped on that open, not whatever the active property says later.
This boundary precedes metrics, encoding and the preview split. A previously
admitted picture can finish after a switch. Neither that picture nor a
buffer waiting inside the selector can prove the next choice. When a
camera returns, a queued raw frame at or before the last admitted running
time cannot replace black at that same instant. Wait for an advancing
frame before counting it. Do not fill gaps or retime the other tracks.
Repeats that the rate converter makes for a slower camera pass once a
picture of that open has passed, so the output keeps its frame rate. They
are never counted and prove nothing.

**Cameras opened through a node [EXISTS, host tests only].** `/dev/videoN`
names whichever camera has it at that moment. After the transport connects,
`play_state::open_nodes` opens each MJPEG or USB raw source on its own at
READY. `Session::refuse_moved_cameras` then compares the open `device-fd`
with the kernel's entry and the USB unit each leg was built from. It decides
as for a libuvc camera that moved: refuse the pick, drop a spare or a layout's
second camera until it rejoins, reselect for an automatic Start or a live
rebuild. Nothing plays before that.

A libuvc source opens its exact USB address later, at PAUSED. If an unused
one fails there, `Watch::set_aside_lost` takes it out and the rest play.
A layout has no selector to fall back on: losing its second libuvc camera
in that last step still fails the Start.

`engine/program_map.rs` completes the local mux's opening PMTs before
the appsink callback. Use the bound video PID and codec and the linked
AAC or stereo Opus pads. Do not wait for sound: an attached track can stay
silent. Early sound gets its maps and clock from `engine/program_clock.rs`,
always [on the picture's track](../EGRESS.md#program-clock). Optional network audio with no pad
at the first map joins later. Keep each table in its original packet.
Standby and transport replacement do not restart program discovery.

`engine/program_picture.rs` follows the actual program mux video PID in the
appsink callback. The local graph requires byte-stream, access-unit alignment.
One first slice starts video. Two completed picture units, settled PLAYING,
the existing production and link/send check and no pending revocation are
required for confirmation. The counters still require two production groups
and two sends, with the same send waiver during spooling or reconnect.
A switch snapshots raw admissions: count two
completions beyond that snapshot, including the debt for old queued frames.
The argument requires at most one progressive coded picture per raw input
after the switch. There is no raw cut on composition or passthrough.
Malformed transport or uncertain accounting cannot prove a settings change.
This is local program evidence, not proof of remote reception, camera health
for every tile, or a change to `frames_emitted`.

Before tearing down a layout, test picture or network stream, Apply checks
the pending Start against the same proof as the supervision tick. It does
not wait for missing video or restart an unproven program.

If a layout loses its main camera, the stand-in or resumed layout can
supply the first proof or replace an older one. Only a camera that
passes the picture check can replace the saved camera, never standby.
Keep the requested layout in intent, not in a single-camera proof.
If Apply catches a cut on the stand-in graph, it gives the selected
camera up to one preflight gate window to prove its pictures. This
does not restart the window at each cut. Without proof, the engine
refuses the edit before teardown. A live layout edit needs no teardown.

Only a committed Switch supersedes the layout cut. Clearing a return
request during Stop does not prove the selected camera. An untargeted
Stop still queues for lifecycle custody. If it clears the wait while
the cut lacks proof, Apply refuses before `applying` and Stop retires
the graph. A matching targeted Stop can decide the verdict under the
state lock while Apply holds lifecycle custody.

For cameras, the second picture can arrive between
the check that saves a known-good configuration and Apply's live check.
If the live check passes and there is no saved target, keep the proven
camera and its settings for this Apply before retiring the graph. An
unconfirmed trial still needs a previously proven target.

Only a real camera can start a capture stream. A working replacement can
fail over to an advancing spare, or to black with the missing routes retained.
An expired silent trial cannot turn that rescue into an acceptance. Keep the
ordinary five-second opportunity after the PLAYING request and one shared
outcome window. Verified audio keeps its outer request deadline. Polling
does not extend these windows for each camera. Blocking native operations
are not wall-clock promises.

Refuse an output edit before teardown on black standby or when a layout
has already lost both cameras. A frozen main picture is not a live input.
If only the inset survives, rebuild on it and keep the ordered pair for
return. Check again before publishing Applying and before retiring the graph.
If both cameras disappear between those checks, report Reverted with
`no_camera` for a confirmed original, without trying the new settings.
An unconfirmed original stays unconfirmed. The normal layout suspension
still switches to standby after its grace period and restores the layout
when both cameras return. A live inset pick can still take the slot from
a queued rejoin. Loss after retirement follows rollback rules.

After a confirmed loss, a real input can still be open behind black.
Keep it eligible. Do not infer an empty roster or confirm the replacement
from black. A spare must advance and meet the send check in the original
window. At timeout keep a viable stream unconfirmed and keep watching for
the spare. A trial that starts without a camera can revert once and
restore the previous settings on black. If the selected camera drops,
keep the trial that carries standby even if the last warming spare then
fails. Losing a spare behind black does not start a new cut. A spare
lost before the first send cannot claim later sends as prior delivery.
For camera EOS use the moment it enters the leg's queue, not when the
queue posts the error. A flush or new segment clears that observation.
If the original program enters standby during preflight, leave it on air.
Check pictures after a trial cut and report `picture_unconfirmed_live`,
not Applied. A rollback already sending the previous settings can prove that program
on standby and report Reverted. Every camera cut to black starts
standby accounting. Restore the saved bitrate bounds on a successful exit.

A camera can fail after its probe, even after playback starts but before
rollback is confirmed. A failure from the selected source counts even
while the kernel still lists it. Release the failed graph before building
its replacement. If the backup also fails at open, select again from the
remaining cameras or use black standby. Keep the original pick. All graphs,
their handoffs and the program check share one rollback deadline.

If a camera rollback fails, the engine can use the remaining time for one
black producer after verified retirement. It opens no camera or microphone.
The original places and microphone factories remain available for rejoin.
The audio worker starts only after the outcome gate. Only proven standby
can report Reverted. Stop, quarantine and expired deadlines prevent this
launch. A delivering trial is still protected before rollback starts.

**A new size from the running encoder [PARTIAL: host tests only, no board proof].**
A `change-config` that asks for a resolution and nothing else keeps the graph when the
running encoder can make that size. `config_change/encoder_size.rs` decides it under the
state lock, right before the point where a graph would be retired. All of this must hold:

- A confirmed camera transcode, with its own camera on air. No layout, suspension, backup
  in place of the pick or unconfirmed trial.
- The new size has the shape of `Session::canvas`, the size every input was built for, and
  is not larger. The canvas is at most 1080p and the preview keeps its size.
- The encoder lists `width` and `height` as changeable while it plays. `x264enc` does not.
- The connection is up and nothing plays from the spool.

Every other change still replaces the graph, and so does a size beyond the canvas. After
a Start at 720p, the first change to 1080p opens the camera again.

A probe in front of the encoder writes both sides before one picture. Nothing asks for a
keyframe then, as the change makes its own. A request goes out halfway through the
window if none came. `applied` needs a whole keyframe that declares the new size in its
own sequence header, in chunks of the send ring that the transport accepted. The caps
after the encoder do not count: they repeat what it says about itself. A chunk that was
dropped, cut short or put on disk does not count either, so the next keyframe has to.

Without that proof in one outcome window, the encoder gets its old size back the same way
and the reply is `reverted` with `gate_timeout`. If the encoder fails, or cannot prove the
old size either, the ordinary rollback replaces the graph. Losing the camera meanwhile is
an ordinary live loss: black has the new size too, so the size can still be `applied`,
and the camera rejoins at the canvas. A camera already lost before the change refuses it
with `no_camera`.

Start processes pending losses before it commits. Losing an unused input
does not revoke the chosen camera or start a shorter wait. Only a cut to
a different open starts the spare's first-frame check. If a primary error
and a secondary HDMI change arrive together in a composition, record the
primary fault for suspension and handle the changed input too. A driver
error and a source change on the same camera are one loss.

Camera errors are recorded at posting against the open, not against a
reusable device name. Bus notifications only wake the owner. Reserve a
destructive HDMI read before dropping the engine lock. A change followed by
a watch failure still delivers the change. Process loss before success.
Select a surviving input before trying to unlink a failed one. A busy sink
stays owned by the graph; only an inactive retired pad may cancel its own
clock wait. An immediate replug can use the previous push completion signal
for up to one 20 ms tick, including when the same camera returns under a
new device number. If the sink is still busy, it stays in custody for the
next tick. Only retirement can flush the program queue.

`rollback_failed` with `picture_unconfirmed_live` reports no new size and
installs no settings. The actual graph remains observable. Keep accepted
intent, the proved rollback recipe and its mode owner separate. A later
partial edit starts from accepted fields, not the live trial. An explicit
input format (including a clear) or pipeline binds to the new selection,
not the previous camera's preset. A [program output](capability-contract.md#live-program-output)
edit alone does not select a camera. A retained
backup can limit its own projection, never the primary intent. See the
[protocol contract](../adr/schema.md#11-change-config--client--server-requestresponse).
Ship compatible client handling before enabling this result in a release.
No new wire field, generated binding, or hardware qualification is implied.
