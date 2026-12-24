<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## UVC DEVICE SELECTION (`libuvch264src` index, 2026-07-27) [EXISTS]

**`libuvch264src` does not open `/dev/videoN`.** It drives the USB device through
libuvc, so the `device_path` every other capture family threads through
(`HdmiV4l2 { device }`, `Mjpeg { device }`, `Camlink { device }`) means nothing to
it. Its one selection input is the `index` property — a device SELECTOR accepting
an ordinal (`"0"`), `"vid:pid"`, `"serial:<sn>"`, or `"bus:<bus>:<addr>"`.

`InputKind::UvcH264`/`UvcH265` used to hardcode `index: None` at every construction
site, and the field was typed `Option<u32>` so it could not have carried anything
else. The element therefore ran on its `"0"` default — **whichever UVC device
libuvc enumerates first, which has nothing to do with the operator's pick.**

On a Rock 5B+ with a DJI Osmo Pocket 3 (`2ca3:0023`, `/dev/video3`) selected and a
RØDE HDMI-to-USB-C (`19f7:0080`) also attached, that default opened the RØDE
3 runs out of 3:

```
index=0            → "device exposes no H264/H265 format" (YUY2 + MJPG only)
                   → uvc_error_t=-12 → not-negotiated (-4)
index=2ca3:0023    → Negotiated caps: video/x-h264 3840x2160@60/1, frames flow
```

The two operator-visible faces of the same defect:

- **Idle preview** has ONE leg, so the failure surfaces: `preview-error` /
  `pipeline-failed` within ~110 ms, deterministic.
- **A stream session** has `fallbackswitch` and the post-splice degrade path, so
  the dead leg is dropped and another takes over — `start` answers
  `success: true` while `active_encode.active_input` reports `/dev/video0`. The
  operator picked the Osmo and got HDMI, silently. (This is also the most likely
  explanation for the ~30 % intermittent `set PLAYING: Element failed to change its
  state` recorded during PR #82's verification.)

`sources::resolve_uvc_selector(root, device)` builds the selector and
`libuvc_matched_kind` / `explicit_input_kind` thread it in; the field is
`Option<String>`. `root` (the directory holding the `/sys` to read, `/` in
production) was added to the public signature in 2026-12. Every caller in this
repository passes it. The crates are not on a registry (`publish = false`), but that
does not rule out a Rust project taking them by git or path: one calling
`resolve_uvc_selector` must add the argument.

### Three tiers, resolved fresh at every open (2026-07-31)

`vid:pid` alone cannot name ONE unit: two cameras of the same model share it and
the element takes the first of the pair. `sources::uvc_selector` therefore reads
the facts the element actually matches on out of the device's own USB directory
in `/sys` — the same ascent `physical_group` performs — and prefers, in order:

| Tier | Form | Source | Survives a replug? |
|---|---|---|---|
| 1 | `serial:<sn>` | USB dir `serial` | yes — any port |
| 2 | `bus:<busnum>:<devnum>` | USB dir `busnum`/`devnum` | no — valid for THIS open only |
| 3 | `vid:pid` | `PlatformHints` (`naming::uvc_device_selector`) | yes, but ambiguous |

**Neither sharper tier is derivable from `DiscoveredDevice`, which is why the
sysfs read exists.** `DiscoveredDevice::serial` carries GStreamer's udev-style
`ID_SERIAL` (`DJI_DJIPocket3_123456789ABCDEF`) while libuvc matches the bare USB
`iSerialNumber` (`123456789ABCDEF`) — passing the former is worse than passing
nothing, because the element answers `No UVC device matching "serial:…"` and the
leg fails outright (verified on the board). `PlatformHints::bus` holds the
physical port path `usb-fc880000.usb-1`, not libusb's runtime bus/address.

**A serial must be BOTH plausible AND provably unique.** Vendors ship placeholder
and duplicated serials as routine (ADR-0008 §4). Two measured cases from board
`192.168.78.131`: the Osmo Pocket 3 reports `123456789ABCDEF` (a counting run,
rejected by shape — no per-vendor table), and root hubs `usb1`/`usb2` BOTH report
`xhci-hcd.12.auto`, which passes every plausibility heuristic and is still shared.
So tier 1 additionally requires that exactly ONE device in `/sys/bus/usb/devices`
reports the string; two devices sharing one plausible serial disqualifies it for
both. Unprovable uniqueness counts as not unique.

**The walk is verified before it is trusted.** A `/dev/videoN` index is
reorder-fragile, so the walk can land on hardware that was renumbered onto that
node since discovery. `idVendor`/`idProduct` are re-read off the directory the
walk reached and must match the record; a mismatch degrades to tier 3 rather than
emitting a precise selector for the wrong camera.

**The walk starts from the recorded USB port, then from the node.** Opening a
camera through libuvc takes its node away, and closing it gives the camera the
LOWEST free `videoN` back. A second open can therefore find no node under the
recorded name, or, after two cameras of one model closed in the other order, the
other camera's. `DiscoveredDevice::physical_group_id` (`usb:5-1`) names the port
and outlasts both, and the same `idVendor`/`idProduct` check applies to it.

**Nothing is cached, and that is the point.** `devnum` is re-assigned on every
enumeration, so a cached address names a DIFFERENT unit after a replug.
Resolution runs at open time, off the live `/sys`, and is never written back to
`DiscoveredDevice`. This is the opposite of `physical_group_id`, which IS cached
because it is a topology fact that survives re-enumeration.

**Unchanged:** `stable_identity` (the persisted identity) and `physical_group_id`
(the ADR-0008 group key). This is a transient engine→element handoff only; no
serial is persisted and none enters the group key.

### A verified attachment binds every open of its record (2026-12-18)

One resolution serves more than one open: a Start probes the camera and opens it
again when the program plays after the transport connects (passthrough: the GOP
probe, then the stream), a rejoin probes and then activates, and a composition
secondary swap probes and then attaches. The element matches `serial:` by FIRST
match (gstlibuvcsrc `tests/test_device_select.c`), so a camera with a unique serial
resolved `serial:<sn>` at its probe, and a unit with the same serial plugged in
before the live open and enumerated first took that open while the status still
named the probed camera. Reproduced on the host for transcode and passthrough
Starts and a rejoin (`engine::tests::camera_identity`).

A record carrying the `UsbAttachment` discovery verified (port, bus, address,
sysfs device object) resolves to that unit's exact `bus:<bus>:<address>` for every
open, whatever its serial, with no serial scan. The resolver does not read `/sys`
again for such a record: it names the address discovery recorded. Whether the unit
still stands there is checked by the engine before each open
(`sources::attachment_stands`: the same device object at the same address, and
reporting the `idVendor`/`idProduct` the record names; a unit of another model at
that route is refused, never opened):

| Open | Checked |
|---|---|
| Start, transcode or composition | before the probe, and once the transport has connected, just before the program plays |
| Start, passthrough | before the GOP probe, and just before the program plays |
| Rejoin | before the probe, and just before the leg is activated |
| Composition secondary swap | before the probe, and just before the leg is attached |
| Idle preview | before the pipeline is built |

The probe opens the camera, so the first check comes before it; the last comes
after everything that runs between the probe and the live open.

A camera that no longer stands is refused with `source-changed`, never opened by
another match. At a Start or a rebuild the last check's refusal ends as its probe's
would have: with no other camera a fresh Start fails (a rebuild of a live stream,
including a settings change and its rollback, stands by instead). If another camera
can play, an explicit fresh Start, or a change to a newly picked camera, still fails
when its pick is refused, even beside an identical twin; that change rolls back. Auto uses a playable camera, and a rebuild of a live stream goes
to the next ranked camera while the pick waits to rejoin. A passthrough Start fails even
with other cameras listed, since it carries one; a composition primary fails the
Start and a secondary is degraded. The
camera the operator intends, the incoming codec reported, the leg on air, the notices
and the transport's pace are decided over the same set of refused cameras either way.
So is the order they wait in: discovery order, then the cameras already known lost,
whichever check refused each (`Session::refuse_moved_cameras`). That order picks the
first camera back on air when several return to a stream on standby. Cameras lost
while the stream is live still wait in the order they were lost. Live, the stream
keeps standby, and a rejoined leg that fails to start is torn down and waits too,
never reported back. The idle preview answers `source-unavailable`. The camera
comes back once discovery lists it with a fresh attachment.

Limits:

- A move between the last check and the open itself, or an address the kernel hands
  to another device in that window, is not guarded. Neither are the opens the element
  makes on its own while it recovers a silent camera: it retries the same address
  (gstlibuvcsrc `docs/agents/properties.md`, `index`) without asking the engine.
- A re-enumerated camera no longer follows by serial, even a unique one: its stale
  record waits as `source-changed` until discovery lists it again.
- When the element resets a silent camera's USB port and the reset re-enumerates
  it onto a new address, an exact `bus:` session retries only its original address
  (gstlibuvcsrc `docs/agents/properties.md`, `index`). The camera does not recover
  in place: its leg is lost, the stream shows black standby (several seconds, longer
  when the element first spends its reset budget) or fails over to another live
  camera, and the camera can rejoin once discovery lists it again. The engine does
  not open another camera in its place. A reset that keeps the address leaves the
  element able to recover in place, without promising that it does. A unique-serial
  camera could recover in place by serial after a re-enumerating reset; a
  placeholder-serial camera (DJI Osmo Pocket 3) already took this path.
- A re-enumerated camera's old record stays listed until discovery commits the
  change, about 250 ms (`registry::DEFAULT_DEBOUNCE`) after it observes it. A Start in
  that window refuses that camera with `source-changed`: the Start fails if it is the
  only one, and otherwise goes ahead as above. That is the stale-record window, not
  the whole outage: the camera is then absent until discovery has probed it again,
  and only a Start after that can open it.
- Discovery can hold two records it cannot tell apart (same model and serial). Each
  keeps its own attachment, so every open names its own record's unit, but a lost
  camera whose node is gone rejoins on the FIRST row with its stable identity
  (`capture_resilience::plan_rejoins`), which can be the other unit. A lost camera
  whose node id another unit now holds rejoins as that unit under the same id only
  while no row has its stable identity.

A record without a verified attachment keeps the three tiers.

Coverage: `sources::uvc_selector` tests drive a synthetic `/sys` (dual identical
cameras on distinct ports, the placeholder-serial fallback, the duplicated-serial
disqualification, the mismatched-hardware degrade, the replug re-resolution, the
verified-attachment binding, when it stops standing, and a unit of another model
at its route) +
`engine::tests::camera_identity` (a first-match `libuvch264src` stand-in on a
synthetic `/sys`: a twin before Start, after the probe and during the connect; a
camera moved, replaced by its twin at the same port and address, or reporting
another model, after the probe or during the connect; beside another camera, picked
or automatic, through the rejoin and the promotion dwell, with the codec and notices
reported; each camera of a Start or rebuild refused at either check, in every
combination, compared on all that decides what viewers see next; a launch, an Apply
and a rejoin refused at either check; an operator Start left with no camera, an
internal rebuild on standby; a rejoin with a twin, a move or a failed start before
activation; re-enumeration; an Apply rollback; the idle preview; the
duplicate-identity rejoin choice; the production `/sys`) +
`the_activation_check_degrades_a_moved_secondary_and_fails_a_moved_primary` +
`a_live_swap_opens_the_verified_camera_or_refuses_it` (a swap built from the real
record) + `a_live_swap_never_opens_the_route_of_a_moved_camera` +
`sources::naming` tests (the tier-3 selector itself, hex normalization, the
half-a-pair and no-serial negatives) + `engine::capture_source_tests`
(`uvc_input_kinds_carry_the_selected_device_selector`,
`uvc_source_spec_sets_the_libuvch264src_index_property`, and the
no-vendor-product negative control).

