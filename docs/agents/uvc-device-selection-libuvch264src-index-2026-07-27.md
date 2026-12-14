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

`sources::resolve_uvc_selector(device)` builds the selector and
`libuvc_matched_kind` / `explicit_input_kind` thread it in; the field is
`Option<String>`.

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

Coverage: `sources::uvc_selector` tests drive a synthetic `/sys` (dual identical
cameras on distinct ports, the placeholder-serial fallback, the duplicated-serial
disqualification, the mismatched-hardware degrade, the replug re-resolution) +
`sources::naming` tests (the tier-3 selector itself, hex normalization, the
half-a-pair and no-serial negatives) + `engine::capture_source_tests`
(`uvc_input_kinds_carry_the_selected_device_selector`,
`uvc_source_spec_sets_the_libuvch264src_index_property`, and the
no-vendor-product negative control).

