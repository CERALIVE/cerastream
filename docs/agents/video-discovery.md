# Camera discovery and stock V4L2 [PARTIAL]

`gst_startup.rs` preloads the stock `video4linux2` plugin without letting its
cache-registration probe open host video nodes. The engine's `video_discovery`
coordinator owns udev video inventory. `GstDeviceMonitor` owns audio providers
only. Both publish to `DeviceRegistry`; an audio backend reload must not clear
the camera list. Each kind has one publisher: the monitor commits and emits
audio, the coordinator video, so a camera's events leave in commit order.

**Fresh Start after a replug [EXISTS, host tests only].** The kernel can
expose `/dev/videoN` before udev, format probing and registry debounce finish.
Before resolving orientation, Start gives discovery up to two seconds from
the request to list each camera it names, including the second one of a
layout. A listed or preview-held camera, an absent node and a Start that
opens no camera need no wait. The wait runs outside the lifecycle lock, so
idle backend changes can finish, and Stop can interrupt both it and the
queue for that lock. A camera still missing gets the error of whichever step
looks for it. Live rebuilds never wait, and no other Start deadline moves.

`Inner::start_picks` holds each named camera to the USB unit it was at the
request. `build_cameras` ignores a row of another unit on the same node and
puts back a row that libuvc hides. If the picked unit left during audio
handoff, Start refuses it as `source-changed` before opening any camera.
Only video rows can be picks: a microphone ID stays `device not found`.
This also applies while waiting for a node. Start sees the full device
list, but `Closed` keeps only video rows. When restoring picks and recently
closed cameras, check the row kind before the USB attachment. A microphone
can share that attachment without being a video input. It stays available
for audio and never gets a camera probe or a place to recover after Apply.

A reconnect cannot be told from a twin, so the same camera is refused too:

- Any USB camera that reconnects between the request and its program open,
  even if discovery lists it again before the graph is built.
- An MJPEG or USB raw camera that reconnected just before the request, if
  its old row is still listed when the graph is built.

A name nobody had at the request, or whose listed unit had already left, is
not held. It means whatever discovery lists when the graph is built, so an
H.264 or H.265 camera listed again by then streams. One still on its old
row is refused by its probe.

A camera the release owner retains counts as held until a native NULL check
verifies it. Each retained element has at most one such check in flight, on its own
thread; the owner's lock is never held across native work. Discovery admission
uses the last finished verdict even while another check runs, and
`list-devices` waits at most 250 ms per matching row for a fresh one. A retained
camera whose native state cannot be read
does not stall inventory, hide another camera or delay the coordinator's
shutdown. Start and rejoin admission still read native state directly.

Workers use the stock `v4l2src` caps query on a capture endpoint, and query HDMI
DV timing when advertised ranges need a current signal to become useful.
Discrete modes do not consume periodic timing slots. A failed caps query is
retried with a delay. Discovery starts its 1.2 s quarantine clock only after
it observes a descriptor for the expected video node; dispatch delay never
counts. A probe that returns after that bound is retried. A call that never
returns keeps its worker slot and its device's rows quarantined.
A healthy row is first published with qualified caps; changes to its caps or
identity use an added upsert with the same ID. No remove/add is needed for a
changed row. See [architecture](../ARCHITECTURE.md) and
[supervision](../adr/ADR-0005-supervision.md).

`DiscoveredDevice::with_probed_caps` retains width lists and marks continuous
rate ranges by caps entry for idle preview. When a partial observation omits
a format, its details follow the restored entries. The scalar entries used
by live capture and `list-devices` keep their original representation.

The worker budget is intentionally finite. An exhausted pool logs that new
probes have to wait; a timeout cannot cancel a kernel call. The READY deadline
is a control-plane deadline, not capture or hardware qualification. Measure
initial list and first qualified event through the native paths on identical
inputs before release. Keep Debian's `gstreamer1.0-plugins-good` installed
unmodified. The Rockchip startup checks construct the required factories;
that does not qualify the properties, formats, or state transitions used at
capture time. The shared preview resolver can return a software proposal after a
hardware refusal. On the sealed Rockchip path the live builder omits that
preview branch without failing the program, and the idle builder returns
preview unavailable. Neither builds the software proposal.
