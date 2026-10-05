<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## CAPTURE NODE LOSS (driver bound, node gone — Task 41) [PARTIAL — detection ships, recovery ships DISABLED]

`crates/cerastream-core/src/sources/node_loss.rs`.

**The state.** A USB device is still enumerated, at least one interface is still
bound to `uvcvideo`, and yet it exposes no `/dev/video*`. Seen ONCE on a RØDE
device in device-quality-wave3 (`/dev/video3`+`/dev/video4` vanished while
`10-1:1.0`/`10-1:1.1` still read `uvcvideo`) and **not reproduced in two targeted
re-tests**. It is therefore treated as a possible state to survive, not a confirmed
trigger.

**Why nothing already catches it.** The wave3 rig watched driver symlinks, and the
driver symlink is *present* here — that is what makes it a half-wedge rather than a
detach. The registry is equally blind: GStreamer reports devices by node, and there
is no node. Detection has to come from the USB side, which is why `scan_usb_video`
walks `/sys/bus/usb/devices` instead of `/sys/class/video4linux`. The predicate is
per **device**, never per interface (a UVC camera binds `uvcvideo` on both
VideoControl and VideoStreaming, and only one of them carries the node).

**Two things it must never do.** It must not fire on a libuvc-held device — that
device's node is *supposed* to be gone; structurally such a device fails the
predicate anyway (its interfaces are bound to `usbfs`), and callers additionally
pass their held set as an explicit second guard. And it must not loop: recovery is
one-shot per device per observation, because the mechanism is a logical disconnect
and re-running it on a genuinely dead device would flap the bus forever.

**The knob is the DEVICE-level `authorized`, not the port-level one.** This is the
precise inverse of device-platform-wave4 todo 9: that fault leaves NO USB device
object, so only `usbN-portM/disable` exists there. Here the device object is still
present (its driver is bound), so `/sys/bus/usb/devices/<busN-portM>/authorized`
exists and a `0`→`1` toggle is a logical disconnect + re-enumerate. Verified on the
board rather than assumed — device level: `6-1/authorized` and `6-1.3/authorized`
both present; port level: `authorized` **ABSENT on all 10 ports**, `disable`
present on all 10. Same mechanism as todo 11's rung, different precondition,
different home.

Recovery only counts as recovery if the device comes back past a **stable-identity
barrier** (vendor/product/serial must match, and a video node must exist).
`classify_reenumeration` is split out from the polling loop so the whole decision
table is unit-testable.

**Shipping state: DISABLED by default** (`[recovery] usb_reprobe_enabled = false`).
The detection logic is proven by fault injection (a synthetic sysfs tree presenting
the exact predicate) but the **real-state recovery is unproven** — the board had no
UVC device attached during the drill, so the honest verdict is
`not-reproduced-under-declared-bounds`. Note that a sysfs unbind does NOT reproduce
the target predicate: it removes the *bound* condition, producing a different state.
Enabling by default requires a separate, board-proven commit.

Typed surfacing: `ProcessErrorCode::CaptureUnrecoverable` +
`CaptureUnrecoverableReason` (`crates/cerastream-ipc/src/error.rs`), mirrored in
`bindings/typescript/src/errors.ts`. **Schema only — nothing publishes it yet**; the
binding publish rides the next release. The core→wire mapping is pinned by
`crates/cerastream/tests/capture_unrecoverable_contract.rs` (the two crates cannot
see each other, so the bin is the only place it can be enforced).

