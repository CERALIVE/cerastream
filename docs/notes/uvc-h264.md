# Portable libuvc UVC capture integration

**Status: [EXISTS].** H.264 and H.265 UVC capture use the separately maintained
`gstlibuvcsrc` plugin. Canonical factory: `libuvcsrc`; `libuvch264src` and
`libuvch26xsrc` are aliases of the same implementation. The engine currently
uses `libuvch264src`; its discovery code, graph factories, silicon allowlist and
persisted `libuvch264` / `libuvc_h264` source IDs are unchanged by this rename.

## Capture is portable; acceleration is platform-specific

Userspace libuvc receives UVC H.264/H.265 over USB independently of kernel
version or downstream silicon. RK3588 then uses the CeraLive MPP/RGA stack;
other targets select their own downstream elements. HDMI-RX and explicit
raw/MJPEG families are separate inputs, not replacements for a failed H.26x leg.

The plugin owns stale-probe recovery, generic pixel-rate quirks, SPS/PPS/VPS
caching, IDR gating, PTS estimation and USB recovery. Primary capture, probes,
PiP, preview and re-open must use the same selected implementation. Missing or
unusable H.26x capture fails explicitly, never through generic V4L2 substitution.

The [report-only spike](https://github.com/CERALIVE/gstlibuvcsrc/blob/main/libuvch264src/docs/notes/v4l2src-spike.md)
states **VERDICT: NOT-VIABLE** and recommends:

> **Do not adopt `v4l2src` for capture.** Keep userspace libuvc as the single,
> unified capture path for both DJI and generic UVC H.264/H.265 devices.

## Package contract

The engine has a hard `Depends: gstreamer1.0-libuvcsrc (>> 2026.9.0)`, not Recommends. The
standard image stages this first-party package independently of its REPOS list.
It carries the single plugin binary and pinned libuvc; cerastream must not bundle
a second copy. The producer provides/replaces the old Debian name so existing
engine packages remain satisfiable. Release the engine only after a plugin newer
than 2026.9.0 is published and served. See [packaging](../../packaging/README.md).

Aliases preserve existing golden fixtures. Changing the preferred engine factory
requires separately updating and testing admission; registration alone does not
add a name to the RK3588 silicon allowlist. No discovery behavior is changed here.

## UVC capture dependency

Portable H.264/H.265 capture uses `gstlibuvcsrc`, packaged as
`gstreamer1.0-libuvcsrc`. `libuvcsrc` is the canonical element; the engine's
`libuvch264src` factory remains an alias of that same implementation. See
[the integration contract](uvc-h264.md). No discovery or source-ID
change accompanies this package rename.
