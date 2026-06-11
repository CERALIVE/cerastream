# Note: libuvch264src (UVC/DJI H.264 source) integration

**Status:** decided (Task 28). Single decision below; the `.deb` consequence is
applied in Task 37.

## Context

`gstlibuvch264src` is a GStreamer source element (`libuvch264src`, alias
`libuvch26xsrc`) that pulls an H.264 bitstream directly from DJI action cameras and
UVC devices over **libuvc** (USB), not V4L2. It is a separate CeraLive repo
(canonical branch `main`, Meson-built `.so`), with patched libuvc (UVC 1.5 + H.265)
fetched at build time, and a hardware-independent plugin-load smoke test
(`tests/test_plugin_load.c`) asserting: the plugin registers, both factories exist,
the element is a `GstPushSrc`, the `index` string property defaults to `"0"`, and the
ALWAYS `src` pad advertises `video/x-h264`. It is an **optional** device-image
component — HDMI capture paths bypass it entirely, and it is not in the default image
`REPOS`.

cerastream must reproduce ceracoder's pipelines. The golden-fixture corpus pins this:
**21 fixtures** across `jetson/`, `rk3588/`, and `n100/` (e.g.
`h265_libuvch264_1080p`, `h265_libuvc_h264_1080`) source frames from the
`libuvch264src` element directly, then `h264parse` + a hardware decoder + re-encode.
The two questions for cerastream were: (a) consume the existing element as an external
dependency, or (b) reimplement the capture on `v4l2src`.

Reimplementation on `v4l2src` is a non-starter: these DJI/UVC cameras deliver H.264
over libuvc's USB transport, which `v4l2src` does not speak. Replacing the element
would mean re-creating its libuvc-based USB H.264 pull (and the libuvc UVC-1.5/H.265
patches) inside cerastream — large effort, new maintenance surface, and a guaranteed
behavioral drift from the corpus the boot-parity gate measures against.

## Decision

**Consume `libuvch264src` as an external runtime dependency. cerastream does not
reimplement UVC/DJI H.264 capture.**

- `cerastream-core::graph` builds the `libuvch264src` element by its semantic source
  `Role` (typed handle), exactly as it builds every other source — the element is
  reached through the registry, never re-created. This is the same element the 21
  golden fixtures use, so graph equivalence is preserved.
- `cerastream-hal` selects this source only when a UVC/DJI H.264 capture device is
  present; when the plugin or device is absent, the source is simply unavailable —
  not a fatal error (HDMI and other sources are unaffected).
- The `gstlibuvch264src` repo is **not modified** (per task constraint): cerastream
  links nothing against it and only loads the registered GStreamer plugin at runtime.

## Consequence (the `.deb` wiring lands in Task 37)

- **Soft dependency, not a hard `Depends:`.** The plugin is an optional component and
  HDMI paths never need it, so the cerastream `.deb` declares it as `Recommends:` (the
  packaged `gstlibuvch264src` plugin), keeping cerastream installable on images built
  without UVC-H264 capture support. A hard `Depends:` would wrongly couple every image
  to a plugin most do not use.
- **Availability matrix.** Task 37 records which image profiles ship the plugin (the
  UVC/DJI-capture profiles) versus those that do not (HDMI-only). The matrix is the
  contract the HAL's graceful-degradation path is tested against: on an image without
  the plugin, `libuvch264src`-sourced graphs are unavailable and the HAL falls back to
  the present sources rather than failing to start.
- **Boot-parity coverage is unchanged.** Because the element is consumed as-is, the 21
  `libuvch264`/`libuvc_h264` golden fixtures keep matching the builder output; no
  waiver is needed for the source element itself.
