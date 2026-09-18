# Note: Elgato Cam Link 4K colorspace handling

**Status:** decided (Task 28). Single decision below; the fallback is a contingency,
not an alternative.

## Context

Classification implementation and its limits are now recorded in
[Raw video is not a Cam Link](uvc-raw-classification.md). Discovery lives in
`cerastream-core`, and its cached USB IDs are reused; the historical HAL-discovery
wording below describes the design intent, not the current module ownership.

The Elgato Cam Link 4K exports invalid colorspaces over V4L2: `VIDIOC_ENUM_FMT`
advertises formats the device cannot actually deliver, which makes GStreamer
negotiate a broken caps and produce corrupt colors. ceracoder works around this
with `camlink_workaround/` — an `LD_PRELOAD` shim (`camlink.so`) that intercepts
`ioctl(VIDIOC_ENUM_FMT)` for any card named `"Cam Link 4K"` and rejects every
format index `> 0`, forcing the first format (NV12 at 4K, YUYV at lower
resolutions). It is a process-wide, out-of-band hack: it has to be injected into
the encoder's environment, it keys only on the card name string, and it mutates a
syscall globally rather than constraining the one capture element that needs it.

cerastream builds its GStreamer graph programmatically (no `gst_parse_launch`) and
already discovers devices through `GstDeviceMonitor` in `cerastream-hal`. That gives
us a place to identify the Cam Link 4K precisely (USB vendor:product `0fd9:0066`,
corroborated by the V4L2 card name) and to pin the source caps in-graph, so the fix
lives inside the pipeline instead of in `LD_PRELOAD`.

## Decision

**Force the Cam Link 4K to `YUY2` (YUYV 4:2:2) with an in-graph, source-level caps
constraint, applied only when the HAL identifies the device by USB id.**

- `cerastream-hal` flags a discovered source as the Cam Link 4K by matching the USB
  id (`0fd9:0066`), with the V4L2 card name (`"Cam Link 4K"`) as a secondary check.
- For a flagged device, `cerastream-core::graph` inserts a caps filter
  (`video/x-raw,format=YUY2`) immediately after the `v4l2src`, pinning the format the
  device can actually deliver at the working resolutions. The constraint is scoped to
  that one source element — no global ioctl interception, no process-wide preload.
- For any other capture device the graph is unchanged: the constraint is gated on the
  USB-id match, so it cannot regress non-Cam-Link sources.

## Consequence

- The colorspace workaround becomes a property of the typed `GraphSpec`, testable in
  the golden-fixture equivalence suite like any other caps, and visible at the element
  level instead of hidden in an environment variable.
- The device image no longer needs the `camlink.so` `LD_PRELOAD` in the cerastream
  service environment for the in-graph path; the `camlink_workaround/` submodule stays
  in ceracoder for as long as ceracoder ships, but cerastream does not depend on it.
- HAL device identification must read the USB id (not only the card name), which the
  `GstDeviceMonitor` path already exposes — a small, already-planned addition.

## Fallback (contingency — only if the in-graph constraint proves insufficient)

If in-graph caps filtering does not fully suppress the bad colorspaces on real
hardware (e.g. a firmware revision that misbehaves before negotiation), ship the
existing `camlink.so` shim in the cerastream `.deb` and inject it via the unit's
environment (`LD_PRELOAD`) for the Cam Link 4K only. This is the *same* workaround
ceracoder already ships, kept as a safety net; it does not change the primary
decision above and would be recorded here with the observed failure that triggered
it. Hardware verification happens in the RK3588 QA wave (Task 35/36).
