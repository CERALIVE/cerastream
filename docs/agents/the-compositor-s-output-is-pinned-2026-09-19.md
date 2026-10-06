<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## THE COMPOSITOR'S OUTPUT IS PINNED (2026-09-19) [EXISTS — board-verified on a Rock 5B+]

`rgacompositor` is a `GstVideoAggregator`, and an aggregator fixates its **src**
caps from whatever its sink pads have negotiated **so far**. The engine left that
output unconstrained: the session's requested geometry reached the capture legs
(`composition_caps`) and nothing else, so the program side of the compositor had a
free variable.

When the PRIMARY leg has not negotiated by the time the aggregator fixates, the
only thing left to fixate against is the pad template — `width=[96,…]
height=[64,…]` — so it picks the template MINIMUM. Measured on the board, same
session, minutes apart:

```
working pairing:  <video_compositor> ... to width=(int)1920, height=(int)1080, framerate=(fraction)30/1
                  <venc_bps> applying NV12 1920x1080
crashing pairing: <video_compositor> ... to width=(int)96,   height=(int)64,   framerate=(fraction)25/1
                  <venc_bps> applying NV12 96x64
```

That is fatal rather than cosmetic. The VEPU580 H.265 encoder **accepts** the
96x64 configuration, starts a hardware task, and never raises its completion
interrupt; the kernel resets both `rkvenc-core`s and librockchip-mpp's timeout
path then walks an out-of-range buffer index:

```
mpp: hal_h265e_v580: hal_h265e_vepu580_status_check RKV_ENC_INT_TIMEOUT_ERROR
mpp: hal_bufs: hal_bufs_get_buf invalid input impl 0x… buf_idx 4
systemd[1]: cerastream.service: Main process exited, code=killed, status=11/SEGV
```

The bug inside `hal_bufs_get_buf` is in a **frozen** component (MNH-27 —
`librockchip-mpp1` does not move). The fix therefore removes the INPUT that
reaches it: a capsfilter between the compositor and the encoder takes the degree
of freedom away, so the aggregator can no longer fixate below the session
geometry, and a graph that genuinely cannot reach it fails negotiation cleanly
instead of handing the VEPU580 a frame size its hardware task never completes on.

Four things worth knowing before touching it:

- **`fallbackswitch` gets no pin and must not get one.** It forwards the selected
  leg's already-pinned caps and invents none of its own; a pin there would be a
  behaviour change on the only video path that has ever been proven at scale.
- **The pin and the primary leg share ONE constant** (`COMPOSITOR_PIXEL_FORMAT`).
  The compositor's accumulator and its output are the same surface; spelling them
  separately is a renegotiation per frame waiting to happen.
- **The pin is a crash fix, not a composition fix.** With it the pairing still
  produces almost no output — `rgacompositor` refuses its first aggregate with
  `sink_0 has no primary frame` because the primary `v4l2src` cannot answer an
  upstream latency query while it is still negotiating, which collapses the
  aggregator's deadline to `live:false min:0`. Measured: 9 of 9 runs of that
  pairing SIGSEGV'd on the packaged build; 9 of 9 survive with the pin, the
  working pairing is byte-unaffected (5.2 MB), and `stop` returns cleanly.
- **`force-live` remains construct-only; the incidental panic is now guarded.** It is
  the property that would make the deadline apply despite a failed query, and on
  this plugin it is `construct-only`: the engine sets properties after
  construction. PR #186 observed `property 'force-live' … is not writable` as a
  **panic** at `graph/properties.rs:70`. The platform-neutral property guard now
  returns `GraphError::Property` with `PropertyRejection::ConstructOnly` instead.
  This prevents the panic; it does NOT implement construct-time property support
  or repair the aggregator deadline. See [property writes](../notes/property-writes.md).

