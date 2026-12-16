# Raw video is not a Cam Link

The Rock 5B+ BRIO infrared node exposed GREY/GRAY8, 340×340 at 30 fps, through
`uvcvideo`. Discovery correctly represented it as `video/x-raw`; classification
then incorrectly treated every raw, non-HDMI-RX node as `camlink`. A capless
metadata node could take the same fallback. This was not a BRIO-specific defect.

## Identity and admission

Discovery lives in `cerastream-core::sources::monitor`, not in the HAL. Its
`props::platform_hints` already reads `device.vendor.id` and `device.product.id`
into `PlatformHints`. `uvc_device_selector` normalizes those cached fields.
`DeviceIdentity`/`resolve_identities` derive presentation and stable identity;
they are not a second USB inventory. No new sysfs walk or USB open was added.

- Existing H.265 → H.264 → MJPEG precedence is unchanged.
- The raw branch first checks the existing HDMI-RX driver predicate, unchanged.
- Cam Link requires the normalized pair `0fd9:0066`, corroborated by the exact
  card/display name `Cam Link 4K` (case-insensitive, surrounding whitespace ignored).
  Neither the name alone nor a conflicting/incomplete USB pair is sufficient.
  Other Elgato product IDs are not newly qualified by this change.
- Other raw video is `raw_video`; transport is a separate axis, so the name does
  not assume USB attachment. A node with no usable format is `unknown`. A capless
  HDMI-RX retains `hdmi`, since no cable signal does not remove the physical port.

**Decision: present, but not streamable.** This fix adds no generic raw pipeline,
HAL source ID, selectable mode, decoder or software-conversion fallback. Auto and
explicit Cam Link resolution refuse unrecognized raw devices with typed
`ParamsInvalid` / `raw-capture-not-supported`, before capture construction.
Composition admission excludes those non-startable nodes too. Identified Cam Link
and HDMI capture graphs and the frozen pipeline corpus remain unchanged.

## Wire and rollout

Schema **0.19.0**, carried by bindings **2026.9.9** (published 2026-09-18), adds `RawVideo`/`raw_video` and
`Unknown`/`unknown` without removing or renaming `Camlink`/`camlink`. The existing
`messages` re-export automatically exposes the additions. Both values are
classifications, not selectable `input_mode` families.

**A closed enum addition is not transparent to old validators.** Old Zod bindings
can reject a whole `list-devices` reply containing either value. Publish the new
bindings, update both CeraUI dependency pins and lockfile, and deploy the consumer
before or together with the new engine. No publication is implied by this PR.

## Evidence and limits

The regression suite covers the exact GRAY8 caps projection, generic raw refusal,
USB identity negatives, identified Cam Link continuity, capless metadata, the
BRIO colour node's MJPEG precedence, and both HDMI-RX driver spellings with and
without caps. Rust/TypeScript conformance includes raw and unknown device rows.

On 2026-09-18 a locally built candidate changed the actual Rock `/dev/video9`
from `camlink` to `raw_video`. Its caps, the entire `/dev/video7` colour-device
record, and the HDMI-RX record were unchanged. Boot ID, kernel, and RAUC B remained
unchanged. This was a local binary/UI hotfix, not a package release. Read-only
enumeration does **not** prove a fresh colour-video stream; no capture was started.

**No physical Elgato Cam Link 4K was available.** Cam Link continuity rests on
identity-based unit tests and the unchanged golden-fixture suite, not a hardware run.

## Summary from the former README

Raw-only capture nodes are no longer assumed to be Elgato hardware. The additive
`raw_video` classification remains visible without promising a capture pipeline;
`camlink` requires USB and card identity. See the
[classification contract and rollout warning](uvc-raw-classification.md).
