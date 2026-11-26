# ADR-0008: Physical Device Identity (`physical_group_id`) + the Exact-Capability Contract

## Status

Accepted

## Context

`list-devices` enumerates video and audio capture devices as a FLAT list. Every
row carries its own identity — `input_id`, `device_path`, `stable_id`
(`sources/naming.rs`) — and each of those answers "which device is this?". None
of them answers the question the operator's workflow actually asks:

> **Which audio interface belongs to the camera I just picked?**

A UVC camera is one physical USB device that presents at least two kernel
personalities: a `uvcvideo` video node (`/dev/videoN`) and a `snd_usb_audio`
ALSA card (`hw:N,0`). They are separate `GstDevice`s, surfaced by separate
providers, with separate property namespaces. The engine's own characterization
fixtures (`crates/cerastream/tests/fixtures/device-projection/`) record the gap
exactly — the camera and its own audio interface, projected today:

```json
{ "input_id": "/dev/video1", "media_class": "video",
  "stable_id": "usb:2ca3:0023:123456789ABCDEF" }
{ "input_id": "hw:1,0",      "media_class": "audio",
  "stable_id": "card:Pocket3" }
```

Nothing relates them. `stable_id` cannot: the two personalities land in
different precedence branches of `stable_identity` (`naming.rs:190-234`) — the
video device has `vendor_id`/`product_id` from the v4l2 provider, the ALSA
device has neither, because `device.vendor.id` / `device.product.id` are
PipeWire/gudev property keys (`props.rs:63-64`) and the device image ships no
PipeWire. `alsadeviceprovider` publishes only `alsa.*`, so the audio row falls
all the way to `card:<alsa_card_id>`.

Worse, `stable_id` is not even unique across two units of the same model.
The board's own hardware proves it (2026-07-28): the DJI Osmo Pocket 3 reports
`ATTRS{serial}` = `123456789ABCDEF` — a vendor PLACEHOLDER, identical on every
unit. Two of them on distinct ports therefore project IDENTICAL `stable_id`s:

```json
{ "input_id": "/dev/video1", "stable_id": "usb:2ca3:0023:123456789ABCDEF" }
{ "input_id": "/dev/video2", "stable_id": "usb:2ca3:0023:123456789ABCDEF" }
```

Both facts are locked green as characterization tests
(`engine/tests/device_projection_snapshots.rs`) BEFORE any implementation, so
the field this ADR specifies is provably additive.

The obvious shortcut — a per-model whitelist mapping known vendor/product ids to
their audio partners, the pattern BELABOX uses — is rejected outright (§9). It
does not generalize, it rots on every new camera, and it is precisely the
vendor-conditional logic this project's device path bans.

The second half of this ADR settles a related contract the same UI surface
depends on: what a device's reported capability list MEANS, and who is allowed
to modify it (§10).

## Decisions

### 1. Video derivation — sysfs walk from the v4l2 class link

For a `DeviceKind::Video` device with a `/dev/videoN` path:

1. Take the node basename: `/dev/video1` → `video1`.
2. Resolve `/sys/class/video4linux/video1/device` with `realpath` (canonicalize
   the symlink).
3. From that directory, ascend parent-by-parent to the NEAREST ancestor that
   contains BOTH an `idVendor` and an `idProduct` file. That directory is the
   USB **device** directory (a USB *interface* directory has neither).
4. If no such ancestor exists before the filesystem root, the device is not on
   USB — the result is `None` (§6).

A device with no `/dev/videoN` path yields `None`; there is nothing to key on.

### 2. Audio derivation — the same walk from the sound class link

For a `DeviceKind::Audio` device:

1. Resolve the ALSA card NUMBER `N`. Prefer the numeric form the device path
   carries (`hw:1,0` → `1`). When the path names the card by id instead
   (`hw:CARD=Pocket3,DEV=0`, `plughw:CARD=Pocket3`) or carries no card at all,
   match `DiscoveredDevice::alsa_card_id` against the contents of
   `/sys/class/sound/card*/id` and take the matching `card<N>`.
2. Resolve `/sys/class/sound/card<N>/device` with `realpath`.
3. Ascend to the nearest `idVendor`+`idProduct` ancestor — **step 3 of §1,
   verbatim**. The ascent is one shared function; the only per-kind difference
   is which class link starts it.
4. No such ancestor ⇒ `None`.

This is what makes the camera and its audio interface land on the SAME key: two
different class links, two different starting points, one shared USB device
directory ancestor.

### 3. Group key construction — topology token only

The key is:

```
usb:<sysfs-basename-of-the-usb-device-dir>
```

e.g. `/sys/devices/platform/…/usb5/5-1` → basename `5-1` → **`usb:5-1`**.

The `:config.interface` suffix (`5-1:1.0`) is stripped **by construction**, not
by string surgery: the ascent stops at the USB *device* directory, and only USB
*interface* directories carry that suffix. There is no suffix to strip because
we never stand on a directory that has one.

**Normalization applies to the topology token ONLY**: lowercase it (ASCII), and
reject an empty token. Nothing else is normalized — no trimming of digits, no
canonical re-ordering, no vendor-specific rewriting. The serial is never
normalized **because it is never in the key**.

### 4. The serial is NEVER part of the group key

TOPOLOGY ONLY. This is not a preference, it is forced by measured evidence:

- **LIVE BOARD EVIDENCE, 2026-07-28** — the DJI Osmo Pocket 3 on the shipping
  RK3588 reports `ATTRS{serial}` = `123456789ABCDEF`, a placeholder string.
- Vendors ship duplicated and placeholder serials as a matter of routine. A
  serial-bearing group key therefore COLLIDES across two identical devices,
  which is the exact failure a group key exists to prevent: the operator's
  second camera would auto-match the first camera's microphone.

The hardware serial is still useful as a **diagnostic**. It is carried as a
SEPARATE, optional field — `hardware_serial` — and it is:

- never part of `physical_group_id`,
- never used for matching, equality, or selection,
- purely informational (support logs, "which unit is this" triage).

Anything that keys behavior on `hardware_serial` is a bug.

**Scope clarification (2026-07-31).** This rule governs the GROUP KEY and the
persisted identity, both of which must be derivable per-device and must stay
stable across enumerations — which is exactly why a possibly-duplicated serial
cannot enter them. It does not govern the TRANSIENT `libuvch264src` selector
(`sources::uvc_selector`), which is computed at open time, handed to the element,
and discarded. That selector may prefer a serial because it can do what a group
key cannot: it sees the whole live enumeration, so it uses a serial only when
exactly ONE device reports it, and it falls through to the USB bus/address
otherwise. `physical_group_id`, `stable_identity`, and `hardware_serial`'s
diagnostic-only status are all unchanged; nothing in that path persists a serial.

**Separate microphone report proof (2026-11-26).** A pre-Start microphone check
may use a serial-derived *provider report* only on an explicitly qualified
USB capture path. This is neither `hardware_serial` nor a new selector or
physical-unit identity. The producer joins the vetted udev report
to an explicit current capture PCM and counts distinct attachments in the
independently observed USB vendor/product cohort. A multi-PCM receiver is
one attachment. A cohort member that has not produced required route
evidence prevents proof. On PipeWire the current Node, Device and sound-card
generation must also agree before the verified source links by Node serial.
On ALSA the verified source opens the checked PCM through a private profile.
The production qualification table is empty.
Only a device-local keyed proof crosses IPC or survives in the armed-stream
marker; the raw report is not logged, returned, or stored in preferences.
Model-only, placeholder, missing, incomplete and multiple current matches
cannot authorize a Start. One current match may be a different receiver that
reports the very same eligible value. No route possession or capture
guarantee follows. See [the microphone check contract](schema.md#check-mic-routes).

### 5. Collision, stability, and move semantics — stated honestly

| Situation | Behavior | Verdict |
|---|---|---|
| Two identical devices, distinct ports | DISTINCT groups | Correct — topology guarantees it even with identical placeholder serials |
| Same device, same port, across reboots | STABLE — same group id | Correct |
| Same device MOVED to another port | Group id **CHANGES** | Documented and accepted |
| Two devices sharing one USB hub | Distinct groups (distinct ports on the hub) | Correct |
| Non-USB device | `None` | §6 |

The move case is the honest cost of a topology key, and it is **harmless for
this feature**. Auto-matching needs only *same-moment equality* between a camera
and its own audio interfaces — both personalities of one physical device are
always behind the same USB device directory at any given instant, whichever port
that is. Group identity is a *relation*, evaluated fresh on each enumeration; it
is not a persisted handle.

Cross-port **selection continuity** — "the operator picked this camera, keep it
selected after they move it" — remains `stable_id`'s job and is unaffected. The
two identities answer different questions and neither substitutes for the other.

### 6. Non-USB semantics — `None`, and `None` never matches

`physical_group_id` is `None` for every source with no USB device ancestor:

- the SoC HDMI-RX port (`rk_hdmirx`, `stable_id: port:fdee0000.hdmirx-controller`),
- onboard/analog audio codecs (`rockchipes8388`),
- Bluetooth audio,
- the test-pattern source and any other synthetic source.

**Item C rule — a `None` group NEVER auto-matches anything.** Not another
`None`, not itself, not a USB group. Two devices are in the same physical group
if and only if BOTH have `Some(key)` AND the keys are equal. `None == None` is
explicitly NOT a match; treating it as one would merge every onboard and HDMI
source into one bogus group.

### 7. `physical_group_id` SUPPLEMENTS `stable_id` — it never replaces it

- `stable_identity` (`naming.rs:190-234`) is **untouched**. Not extended, not
  reordered, not re-derived.
- Saved operator selections stay keyed on `stable_id`. No migration, no dual
  read, no fallback chain.
- `physical_group_id` is an ADDITIVE optional field. Its absence must be
  indistinguishable from a legacy producer: `#[serde(default,
  skip_serializing_if = "Option::is_none")]`, exactly like `stable_id`,
  `product_name` and `transport` before it (`messages.rs:566-581`).
- No existing field's value may change. The characterization fixtures in
  `crates/cerastream/tests/fixtures/device-projection/` are the enforcement: the
  ONLY legal diff when this field lands is one new key per device object.

### 8. Portability — a plain sysfs walk, identical on x86

The algorithm reads `/sys/class/video4linux/`, `/sys/class/sound/`, and USB
device directories. These are Linux kernel interfaces, not SoC or vendor
interfaces; the walk is byte-identical on x86 and on RK3588.

Evidence scoping is deliberate and narrow:

- **Fixture-proven**: the walk is implemented against an injectable filesystem
  root so a synthetic sysfs tree drives it in unit tests on any host. That is
  the portability proof — a test, not an assertion.
- **RK3588 instance proof**: the Metis F51 board (2026-07-28) is a single
  real-hardware instance confirming the sysfs layout the fixtures model.
- **No claim beyond that.** This ADR does NOT claim x86 board validation, and it
  does not claim any non-Linux support. A future x86 target re-runs the same
  fixtures plus one instance proof.

### 9. REJECTED — the BELABOX per-model whitelist

A table of `{vendor_id, product_id} → known audio partner` is explicitly
rejected as the derivation mechanism.

- It is vendor-conditional logic in the device path, which this project bans.
- It fails closed on every camera not yet in the table — the common case.
- It rots: every firmware revision and every new model is a code change.
- It cannot distinguish two units of the same model at all, which is the very
  case §4's board evidence puts in front of us.

**No vendor, model, product-id or display-name conditional may appear anywhere
in the implementation of this design.** The sysfs walk is uniform across all
hardware.

### 10. Exact-capability contract — per-`media_type` mode ladders are the ONLY truth

Settled here because the same `list-devices` payload carries it.

- A device's capability list is the flat `CaptureCap` cross-product
  `devices.rs::caps_for` produces: one entry per real
  `{media_type × width×height × framerate}` mode, bounded by
  `MAX_CAPS_PER_DEVICE`, `caps: None` when the device enumerated nothing.
- **The per-`media_type` mode ladder is the ONLY truth.** A resolution offered
  under `video/x-h264` says nothing about what `image/jpeg` offers on the same
  device. This is the frontend #244 precedent: unioning the ladders produced a
  resolution/framerate pair the device could not actually deliver, and the leg
  failed `not-negotiated`.
- **The engine reports the ladders VERBATIM.** No widening, no synthesis, no
  "reasonable default" injected for a media type the device did not advertise.
  Verified by todo 8.
- **The UI and the save path may never invent or union.** A consumer may filter
  and it may display, but it may not construct a mode the engine did not report,
  and it may not merge two media types' ladders into one list. Enforced by
  todo 11.

### 11. Mechanism — the walker reads sysfs DIRECTLY, once, at discovery

Two mechanism decisions, both load-bearing:

**(a) sysfs, not GStreamer props.** Provider properties are best-effort and
namespace-fragmented (`props.rs:21-31`, and the whole module doc explaining why
a single-provider key lookup is a bug class). `PlatformHints::bus` is not a
usable substitute either — it holds the controller-relative port path
(`usb-xhci-hcd.0.auto-1.2`), a DIFFERENT namespace from the sysfs basename
(`5-1`). The two do not coincide, so the group key cannot be derived from the
hint. The walker is keyed only from data we already hold reliably: the video
node path and the ALSA card number/id. `props.rs` is UNCHANGED by this design.

**(b) Computed at DISCOVERY, not at projection.** The group id is resolved in
`monitor::to_discovered` and stored on `DiscoveredDevice`. It must NOT be
recomputed in the `list-devices` projection, because while a camera is held open
through libuvc its `uvcvideo` driver is detached and
`/sys/class/video4linux/videoN` **no longer exists** (`held_devices.rs` module
doc). A projection-time walk would return `None` for exactly the device the
operator is streaming from. The held record is a snapshot taken while the node
was present, so the value survives the hold — and `merge_held` needs no change
at all.

A single attach point in `to_discovered` covers BOTH discovery paths: the
`GstDeviceMonitor` bus path (`monitor.rs:229-235`) and the ALSA rescan path,
which normalizes through the same function (`alsa_hotplug.rs:248`).
`reconcile_alsa_cards` (`alsa_hotplug.rs:112-145`) therefore requires no change.

### 12. Implementation skeleton for todo 8 (names only — contract, not bodies)

**New module** — `crates/cerastream-core/src/sources/physical_group.rs`, a
sibling of `naming.rs` / `props.rs` / `alsa_hotplug.rs`:

| Name | Signature shape | Role |
|---|---|---|
| `physical_group_id` | `pub fn physical_group_id(device: &DiscoveredDevice) -> Option<String>` | Public entry, mirrors `naming::stable_identity`'s shape. Reads the real `/sys`. |
| `group_id_under_root` | `pub(super) fn group_id_under_root(root: &Path, device: &DiscoveredDevice) -> Option<String>` | The same walk with an injectable filesystem root — the §8 portability seam. |
| `class_link_for` | `fn class_link_for(root: &Path, device: &DiscoveredDevice) -> Option<PathBuf>` | `/sys/class/video4linux/<node>/device` or `/sys/class/sound/card<N>/device`. |
| `ascend_to_usb_device` | `fn ascend_to_usb_device(start: &Path) -> Option<PathBuf>` | §1 step 3 — shared by both kinds. |
| `usb_group_key` | `fn usb_group_key(usb_dir: &Path) -> Option<String>` | Basename → lowercase → `usb:<token>`. |
| `video_node_name` | `fn video_node_name(path: &str) -> Option<&str>` | `/dev/video1` → `video1`. |
| `alsa_card_number` | `fn alsa_card_number(root: &Path, device: &DiscoveredDevice) -> Option<u32>` | §2 step 1, including the `card*/id` match. |
| `hardware_serial` | `fn hardware_serial(usb_dir: &Path) -> Option<String>` | The §4 diagnostic field, read from the USB device dir's `serial`. |
| `same_physical_group` | `pub fn same_physical_group(a: Option<&str>, b: Option<&str>) -> bool` | The §6 Item C rule in one place: `Some(x) == Some(y)`, `None` never matches. |

**Modified — additive only:**

| File | Change |
|---|---|
| `sources/device.rs:185-205` | `DiscoveredDevice`: add `pub physical_group_id: Option<String>` and `pub hardware_serial: Option<String>`; default both `None` in `new()` (`:207-232`); add `with_physical_group_id` beside `with_alsa_card_id` (`:286-290`) |
| `sources/monitor.rs:293-303` | `to_discovered`: populate both new fields from `physical_group::physical_group_id` — the SOLE call site (§11b) |
| `sources/mod.rs` | `mod physical_group;` + re-export `physical_group_id`, `same_physical_group` |
| `engine/devices.rs:45-59` | `map_device`: copy both fields onto `CaptureDevice` |
| `ipc/messages.rs:542-582` | `CaptureDevice`: add `physical_group_id` and `hardware_serial`, both `#[serde(default, skip_serializing_if = "Option::is_none")]`, after `stable_id` |
| `docs/adr/schema.md` | Document both fields as additive in `captureDeviceSchema` |

**Explicitly UNCHANGED:** `sources/naming.rs` (all of it, `stable_identity`
`:190-234` in particular), `sources/props.rs`, `sources/alsa_hotplug.rs`,
`engine/held_devices.rs`.

**Test skeleton names for todo 8** (names are the contract; bodies are todo 8's):

*Unit — `crates/cerastream-core/src/sources/physical_group.rs`, against a
synthetic sysfs tree under an injectable root:*

- `a_camera_and_its_audio_interface_resolve_to_the_same_group`
- `two_identical_cameras_on_distinct_ports_resolve_to_distinct_groups`
- `an_identical_placeholder_serial_does_not_collapse_two_groups`
- `the_group_key_is_the_usb_device_dir_never_the_interface_dir`
- `the_topology_token_is_lowercased_and_nothing_else_is_normalized`
- `an_alsa_card_named_by_id_resolves_through_the_card_id_file`
- `a_non_usb_video_node_has_no_group`
- `an_onboard_audio_card_has_no_group`
- `a_device_with_no_path_has_no_group`
- `an_ascent_that_reaches_the_root_without_a_usb_device_dir_yields_none`
- `the_hardware_serial_is_read_but_never_enters_the_key`
- `a_none_group_never_matches_another_none_group`
- `the_same_tree_yields_the_same_key_across_runs`

*Projection — `crates/cerastream/src/engine/tests/device_projection_snapshots.rs`:*

- `list_devices_projection_matches_its_committed_snapshots` (EXISTING — the
  fixtures are regenerated once, and the diff must be exactly one new key per
  device object; any other change is a regression)
- `the_physical_group_id_is_the_only_new_key_on_the_wire`
- `a_held_libuvc_camera_keeps_the_group_id_it_was_discovered_with`

*Contract — `crates/cerastream/src/engine/tests/capture_source.rs`:*

- `the_engine_reports_each_media_types_mode_ladder_verbatim`
- `no_mode_is_synthesized_for_a_media_type_the_device_never_advertised`

## Consequences

**Positive**

- A camera and its own audio interfaces are relatable on the wire, with no
  per-model table and no vendor conditional anywhere.
- Two identical units are distinguishable even when the vendor ships them with
  the same placeholder serial — the case that motivated this ADR.
- The field is provably additive: the pre-change characterization fixtures are
  committed GREEN, so any drift in an existing field fails CI with a line diff.
- The derivation is testable with zero hardware, on any Linux host, via the
  injectable filesystem root.

**Negative / costs (accepted)**

- Moving a device to another port changes its group id. Accepted: group identity
  is a same-moment relation, and selection continuity is `stable_id`'s job (§5).
- Two extra optional wire fields on every `CaptureDevice`. Bounded and small.
- Discovery does a small bounded filesystem walk per device. It runs once per
  device per enumeration, never in the streaming path.
- Devices behind a USB hub are grouped by their hub port, which is correct but
  means a hub swap is a "move" for every device on it (§5, same accepted cost).

## Constraints this ADR binds on downstream work

- **`stable_identity` (`naming.rs:190-234`) is untouched.** `physical_group_id`
  supplements it. Saved selections stay keyed on `stable_id`. Any change that
  re-derives, reorders or extends `stable_identity` violates this ADR.
- **The serial is never in the group key.** `hardware_serial` is diagnostic
  only. No matching, equality or selection may read it.
- **`None` never auto-matches.** Grouping requires `Some(a) == Some(b)`. Route
  every comparison through `same_physical_group`; never compare the raw
  `Option`s with `==`.
- **No vendor, model, product-id or display-name conditional** may appear in the
  derivation, the grouping, or any consumer of either.
- **The group id is computed at discovery, in `to_discovered`, exactly once.**
  Never in the `list-devices` projection — a held libuvc camera has no sysfs
  node to walk (§11b).
- **The engine reports capability ladders verbatim, per `media_type`.** No
  consumer may union or invent modes (§10).
- **The projection fixtures are the additive proof.** When the field lands, the
  only legal fixture diff is one new key per device object.
