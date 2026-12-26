<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## LIBUVC-HELD DEVICES (the engine's own open is not an unplug, 2026-07-27) [EXISTS]

`libuvch264src` drives its camera through libuvc, and libuvc **detaches the kernel
`uvcvideo` driver** for the whole session. The camera's `/dev/videoN` therefore
DISAPPEARS the moment a UVC-H.264/H.265 leg opens it, and `GstDeviceMonitor`
reports that as a device removal — indistinguishable, to the registry, from an
unplug.

Every presence decision in the engine read that registry, so the engine treated
its OWN open as a disconnect, twice over. Measured on a Rock 5B+ with a DJI Osmo
Pocket 3, from a `start` that had just succeeded:

```
20:43:14  start success=true, pipeline=libuvch264, source=/dev/video1
20:43:16  sources broadcast: /dev/video1 lost=true      <- ~2 s later
20:43:19  active_encode.active_input = /dev/video0      <- failed over to HDMI
```

- `capture_rebind_tick` tore the leg down as `device vanished mid-stream`, so the
  operator's chosen camera was dropped and the stream failed over to another
  input seconds after starting.
- `list-devices` dropped the camera entirely, so CeraUI badged it `Lost` and
  rendered "Device disconnected — Reconnect the device to resume streaming from
  this source" **while the engine was streaming from it**.

`engine/held_devices.rs` makes the ELEMENT the authority for a libuvc-driven leg,
which it already was in fact: only the element holds the device, so only its bus
error is evidence of a real disconnect — and that path exists (see "CAPTURE-LEG
BUS ERRORS"). A capture leg whose resolved `InputKind` is `UvcH264`/`UvcH265`
records the `DiscoveredDevice` it holds on `Leg::held_device`, and both consumers
of "is this device present" union that set over the registry snapshot.

**This is a scoping, not a suppression** — three properties, each regression-locked:

- **Keyed on the leg's resolved `InputKind`, never on a model.** No vendor,
  product or name test appears in it. Every UVC-H.264/H.265 camera behaves the
  same because they all go through libuvc; `HdmiV4l2`/`Mjpeg`/`Camlink` are
  untouched, because for those a missing node genuinely IS a disconnect.
- **Bound to the LEG, not the device.** The record lives on `Leg`, so
  `teardown_capture_leg` — the single path the hotplug reconcile and the
  bus-error degrade share — removes it. A camera whose leg died from a real
  mid-stream USB failure stops being vouched for on the next tick.
- **Nothing is held while idle.** No live leg ⇒ empty set ⇒ a real unplug between
  sessions reports lost exactly as before.

**The gap outlasts the hold.** Discovery lists a camera again only about half a
second after libuvc closes it. An Apply rebuilds the stream at once, and so does
its rollback, so each looked for the cameras the old graph had just closed, found
none, and the stream ended. An automatic rebuild (`internal_transition.rs`) did the
same and stayed on standby, waiting for no camera.

`Inner::rebuild_cameras` therefore keeps the cameras that were present when the
change claimed the stream, until that claim ends, and `Engine::build_cameras` puts
them back for every graph it builds. An automatic rebuild keeps only the held ones:
it must not wait for the discovery lock before its teardown. A row on the same USB
port with the same product is that camera under a new number, so it is dropped, and
the build keeps the ID it was asked for. Only opening such a camera again can tell
whether it is still there.

`list-devices` had the same gap. Between two graphs no leg holds the camera, so
each of 23 live resolution changes on a ROCK 5B+ (December 24, 2026) dropped the
Pocket 3 from the answer, and CeraUI warned for up to 4 seconds that it was lost.
`Rebuild::held` keeps the cameras the replaced graph held, and
`Engine::present_devices` lists them, under the ID the build uses, until the next
graph is live. Every answer checks the USB attachment discovery verified, as for
the idle preview: a camera unplugged or swapped during the change is gone from the
next one. Discovery alone still decides for a camera without that attachment, and
for every family that keeps its V4L2 node.

A rejoin has the gap too, once per attempt. It opens the returned camera twice, for
its probe and for its leg, and no leg holds it before the commit. After a replug on
the same ROCK, three attempts got no picture and the fourth did, and CeraUI went from
"detected again" to "source lost" and back each time. `CaptureRebindCtx::reopening`
records the last rejoin of each USB unit. It is not kept by route: once a camera is
unplugged its route can try a twin of it, and a renumbered camera changes its route.
`Engine::present_devices` lists the camera from the first open until
`SELF_CAUSED_ADD_WINDOW_MS` after the rejoin ends, the time in which discovery adding
it again is still our own doing. Each entry says whether a rejoin or a swap made it, and
only that one ends it: a swap to the same camera can be refused while the rejoin still has
it open. The same attachment check applies to every answer. A
row discovery has for that camera wins, whatever its number, because that is the one
the next rejoin opens. After the window discovery alone decides, so a camera the kernel
never takes back is reported lost. `plan_rebind_tick` never reads this record: it must
not plan an open of a camera that is not back in discovery.

A live swap of a composition's second camera keeps the same record. Its only writer
is `CaptureRebindCtx::keep_listed`, so rejoins and swaps together keep one per USB
unit. The new camera is listed from its probe until its leg holds it, or for the
window after a swap that fails. The old one is listed for the window after the swap
closes it. `prepare_composition_secondary` takes its camera from
`Engine::build_cameras`, the set the change was validated against, so a camera a
swap has just closed can be picked straight back.

**A camera that is closed for good has the gap as well.** After a Stop, after a Start that
failed, and when the idle preview ends, also by a Start that has no use for its camera, no
record above names it. It was not in `list-devices` for that half second, and a Start in
that time, as in a profile change, was refused or ran without its backup. `Inner::closed`
therefore keeps the cameras of the last graph that was retired, and those present when the
last Start began, because a Start closes some itself. `SharedPreviewLegState::closed` does
the same for the preview. A record ends `SELF_CAUSED_ADD_WINDOW_MS` after the close
(`held_devices::Closed`), and every answer checks the USB attachment. `Engine::with_closed`
adds these cameras to `list-devices` and to the cameras a graph is built from. It leaves
out what the running stream knows itself. A Start waits for discovery to list a pick that
was just closed, under whatever number, and opens it by the record if discovery is late.

**A name that was picked stays with its camera until the stream has it.** After a Stop each
camera gets the first free number, so two can come back with traded ones. For as long as a
Start runs, its picks (`Inner::start_picks`) own their names in the list too, and another
camera on such a number gets its own name back, or one of its own. Otherwise the Start would
drop that one as a backup, and turn the picture by the settings of the wrong camera. The
idle preview reads the same record (`held_devices::beside_closed`), so it shows the camera
that `list-devices` names. A name that another camera had only while its number was taken is
still good for a Start and for the preview after that (`held_devices::keep_name`).

**A camera is in the record once.** The stream and the preview each have a record, and between
their two closes discovery can have had the camera back under another number. With both names
in the list a Start opened it twice, and a USB camera can be opened once: the Start failed, or
the stream waited for a camera it already had. The name in the later record counts
(`Closed::recent_with`). A Stop soon after a Start joins its cameras with the record of that
Start by the same rule. A camera that reset itself or was replugged is another USB unit, and the
record can have an entry of the unit that is gone. `held_devices::beside_closed` leaves that out
before it compares anything, or it would pass for a second input of the camera that is there, and
that one would be listed under both names. For a moment discovery can also still have the row of the node a camera
was opened from. `list-devices` drops it, for the stream's cameras and for the preview's. The
simulated camera of the engine tests refuses a second open too.

**One USB device can have two camera inputs, each with a node.** Another node on a camera's
port is not that camera under a new number if the record names it, or if the camera is open
and was opened from another node.

A passthrough session has no leg, so it records its camera itself
(`Session::passthrough_camera`), with the same lifetime rule. A Start's GOP probe
holds nothing once it closes, but its row is still missing then:
`Engine::start_cameras` adds that one camera back for the rest of that Start only.
By then discovery may list it again under a lower free number: a row on the same
USB port with the same product is that camera, so it is dropped, and the Start
builds one leg under the ID it was picked by.

`held_for` is best-effort on purpose: a device whose `InputKind` cannot be
resolved holds nothing, because claiming to hold a device whose leg then fails to
build would keep a genuinely absent device listed for the whole session — the
exact failure this exists to prevent.

**Listing the camera is not enough — its MODE LADDERS have to survive too.** The
registry entry wins a `merge_held` collision because it is FRESHER, and fresher
is not more complete. That was already true of `physical_group_id`
(`carry_physical_identity`); it is equally true one level up, of the per-media
type ladders `modes[]` is projected from. Measured on the board 2026-07-31 while
the engine held the Osmo for an H.264 preview:

```
/dev/video1, /dev/video2       -> No such file or directory
/sys/class/video4linux/        -> video0 only (the HDMI-RX)
/sys/bus/usb/drivers/uvcvideo/ -> no 9-1 binding (driver fully detached)
v4l2-ctl --list-formats-ext    -> Cannot open device
```

So a re-enumeration landing inside the hold window can enumerate NO format at
all, and letting that capless record win erases BOTH ladders of the camera the
operator is streaming from — its MJPEG modes vanish from a device that is still
listed and still working. `sources::mode_ladders::carry_mode_ladders` is the
rule, applied at the same two seams `carry_physical_identity` is
(`registry::flush_collect`'s metadata-refresh branch and `merge_held`): a fresh
observation may UPDATE a ladder but may never ERASE one. It runs PER MEDIA TYPE,
because a node caught part-way through re-registering answers for some formats
and not others, and a whole-list rule would let an H.264-only re-read delete the
MJPEG half. `caps_summary` is rebuilt from the restored entries so the wire
`kind` and `modes[]` cannot disagree about which families the device has.

Board-proven end to end: with the engine holding the Osmo in an H.264 preview
(node gone, `uvcvideo` detached), `list-devices` still returned 13 `image/jpeg`
modes and 13 `video/x-h264` modes — the caps row byte-identical to the idle
baseline (`sha256[0:16] = 70eecdcc7ec99af2` both times).

**Only the held camera's own row gets its ladders and group back.** Its node is gone
while the engine has it open, so its number is free, and the kernel can give it to the
next camera plugged in. Matched by number alone, an H.265 camera was also listed with the
H.264 and MJPEG formats of the camera on air. `merge_held` therefore asks
`another_camera` first: a row of another model (`vid:pid`), or on another USB port, keeps
what discovery read and gets nothing else. A row without a port does not count as another
one, because a read that lands while the node goes away finds none. Nor does an identical
camera on the same port: its formats are the same, and the USB attachment check above
drops the old one wherever no leg holds it.

**Both cameras are listed.** One number is one row, and the held camera had none while the
new one had its number. CeraUI looks for the live camera's identity in the list, so it
warned that a healthy camera was lost. The number is now the held camera's ID for as long
as that is plugged in. The new one is listed by its identity, or by its USB port
(`held_devices::apart`). This also holds for a camera the idle preview has open, between the
two graphs of a change, and right after a close. The next settings change opens the new
one as a backup under that name, unless one camera is passed through. The operator can pick it by the listed name, also
as a second camera or for the preview. If the new one is the stream's own other camera, back after a replug, it
keeps the ID it had and rejoins under it (`StreamCameras::apply`,
[which ID a camera has](../notes/capture-leg-resilience.md#which-id-a-camera-has)).

**A graph asks for a number and means a camera.** Matched by number, a settings change, its
rollback and an automatic rebuild closed the live camera and opened the one that had its
number, and so did a recovery pass after a loss. The stream's camera record (`StreamCameras`)
therefore keeps the last camera of each route from one graph to the next, and
`Engine::without_takers` names a row `another_camera` tells apart from it, or leaves it out of
a running stream, for as long as the route's own camera is still plugged in (`still_plugged_in`: its model is at its USB
port, whatever its address, and udev knows no other serial for it). `build_cameras` and
`stream_devices` go through it; `present_devices`, and so `list-devices`, does not. A camera that fails
to reopen is waited for and rejoins under the number it has now. Two cases stay as they
were, on purpose. Once the route's camera is unplugged, whatever has its number takes over, also
the stream's own backup. And an operator who picks a lost camera's number gets the camera
`list-devices` shows there (`Rebuild::picked`). While the route's camera is live, its number is
always that camera.

**The stream's own cameras never hide each other from recovery.** A hub that drops both can
bring them back on each other's numbers, and with the plain filter each then kept the other one
out for good. A recovery pass therefore uses `Engine::returning_cameras`, which leaves out only
a camera that is new to the stream. `Engine::set_aside_taken` lets the one whose number is taken
wait under its identity, `rename_route` takes the number off its record, and `move_picks` off
the stored settings, so that the next rebuild does not hide the other one either.

**A returned camera's settings follow it to its new number.** Any other camera can get the old
one. `move_picks` renames the stored pick and the other stored names, and `move_layout` does so
for layouts. Suspended passthrough keeps the number that was picked, unless its camera was set
aside: then another camera of the stream has that number.

**It does not make the node survive, and it is not the whole fix.** The node is
still gone while the camera is open. Making it come BACK afterwards — rather than
leaving the USB interface bound to no driver at all until a manual
`unbind`/`bind` — is a libuvc-side teardown fix (CeraLive/libuvc: `uvc_close` now
stops the self-re-arming VideoControl status transfer before releasing that
interface, and releases every claimed interface with VideoControl LAST).

Coverage: `engine/tests/change_presence.rs` lists the camera at each step of an
Apply and of an automatic rebuild, and not after an unplug or a swap during either.
`engine/tests/rejoin_presence.rs` does the same for failing rejoins, and for an Apply
right after one, and `engine/tests/stop_camera/secondary_presence.rs` for both cameras
of a live swap.
`engine::held_devices` unit tests cover the predicate over every capture
family, and the merge, plus four `engine/tests/capture_resilience.rs` cases — a
held leg survives its node vanishing, a held device stays in `list-devices`, an
MJPEG leg still degrades (the negative control), and a degraded leg stops
vouching for its device. `engine/tests/number_reuse.rs` lists another camera on the number
of an open one, `engine/tests/number_taken.rs` rebuilds, rolls back and recovers a stream
beside one, `engine/tests/lost_together.rs` loses both cameras of a stream, and
`engine/tests/take_over.rs` pins who takes over after an unplug.
`engine/tests/closed_camera.rs` lists the cameras after a Stop, a failed Start, a preview
that ended, and starts again before discovery has them back.

Policy record: [`docs/notes/capture-leg-resilience.md`](../notes/capture-leg-resilience.md) §7.

