# The compositor's output caps, and the SIGSEGV they were reaching

Date: 2026-09-19. Board: Radxa Rock 5B+, production slot B, kernel
`7.2.0-ceralive-rk3588`, packaged `cerastream 2026.9.5+eb86f16`
(`dpkg -V` clean), `gstreamer1.0-rockchip-ceralive 1.14.4+ceralive.6`,
`librga2-ceralive 1.10.5+ceralive.1`, `librockchip-mpp1 1.5.0-1`.

Fixture: Logitech BRIO (`usb_mjpeg`, `/dev/video10`) and DJI Osmo Pocket 3
(`libuvch264`, `/dev/video3`) — two physically distinct cameras on two different
xHCI controllers.

## The symptom

A composition whose PRIMARY is the BRIO and whose SECONDARY is the Osmo killed
the engine ~4 s after `start`. The reverse pairing works.

```
cerastream[PID]: preview: the preview branch is encoding in hardware
mpp[PID]: hal_h265e_v580: hal_h265e_vepu580_status_check RKV_ENC_INT_TIMEOUT_ERROR
mpp[PID]: hal_h265e_v580: hal_h265e_v580_wait poll cmd failed -1 status 256
mpp[PID]: hal_bufs: hal_bufs_get_buf invalid input impl 0x… buf_idx 4
systemd[1]: cerastream.service: Main process exited, code=killed, status=11/SEGV
kernel:   mpp_rkvenc2 fdbd0000.rkvenc-core: found error status 00000100 / resetting... / reset done
kernel:   mpp_rkvenc2 fdbe0000.rkvenc-core: found error status 00000100 / resetting... / reset done
```

## It is not contention, and the timing says so

Measured from the `start` RPC, three consecutive reproductions:

| mark | run 1 | run 2 | run 3 |
|---|---|---|---|
| engine MPP init | +0.53 s | +0.55 s | +0.55 s |
| `librga` | +2.04 s | +2.08 s | +2.07 s |
| `preview branch is encoding in hardware` | +2.77 s | +2.73 s | +2.57 s |
| `RKV_ENC_INT_TIMEOUT_ERROR` | +3.12 s | +3.08 s | +2.92 s |
| **SIGSEGV** | **+4.08 s** | **+4.06 s** | **+3.89 s** |

The MPP timeout lands a near-constant **345–349 ms** after the preview branch
line and the crash **961–983 ms** after the timeout. This fires on essentially
the first encode task. It is not a load- or duration-dependent failure, and no
amount of sustained streaming is needed to provoke it.

The `cma: __cma_alloc_frozen … ret: -4` burst is **after** the SIGSEGV
(`-4` is `EINTR`: allocations interrupted by the dying process) and CMA reads
`6376 free of 8192` at the moment of failure. It is a consequence.

## Root cause

`rgacompositor` is a `GstVideoAggregator`. An aggregator fixates its **src** caps
from whatever its sink pads have negotiated so far, and the engine pinned the
session geometry onto the capture LEGS only — the compositor's output was a free
variable. With `GST_DEBUG` on the board, same session:

```
working   <video_compositor> fixate … to width=(int)1920, height=(int)1080, framerate=(fraction)30/1
          <venc_bps> applying NV12 1920x1080

crashing  <video_compositor> fixate … to width=(int)96,   height=(int)64,   framerate=(fraction)25/1
          <venc_bps> applying NV12 96x64
          <mppallocator2> import dmafd: 89 (9216)        # 96*64*1.5 = 9216
```

`96x64` is `rgacompositor`'s own pad-template minimum (`width=[ 96, … ]
height=[ 64, … ]`). It is what the aggregator picks when it has to fixate with no
sink pad configured yet — which is the case when the PRIMARY leg is the one still
being brought up.

Why the primary leg is late, and why only in this order: the BRIO's `v4l2src`
cannot answer an upstream latency query while it is still negotiating
(`Can't give latency since framerate isn't fixated !`), which makes the
aggregator's own query fail and collapses its configured latency to
`live:false min:0 max:-1`. The Osmo's `libuvch264src` answers, so with the Osmo
as primary the compositor gets `live:true min:99999999` and waits.

| run | `isn't fixated` | compositor latency-query failures | configured latency |
|---|---|---|---|
| Osmo primary (works) | 0 | 0 | `live:true min:99999999 max:1099999999` |
| BRIO primary (h265, SEGV) | 3 | 3 | `live:false min:0 max:-1` |
| BRIO primary (h264, survives) | 3 | 3 | `live:false min:0 max:-1` |

The VEPU580 H.265 encoder then accepts the 96x64 configuration, starts a
hardware task, and never raises its completion interrupt. `librockchip-mpp1` is
frozen (MNH-27), so its out-of-range `hal_bufs_get_buf` cannot be repaired in
place — the fix has to stop that input ever reaching it.

## What was ruled out, on the board

| hypothesis | test | result |
|---|---|---|
| a leg cannot produce its pad format | each real leg chain to `fakesink`, both formats | BRIO NV12/BGRA and Osmo NV12/BGRA all **PASS** |
| the layout matters | `pbp-left-right` | crashes identically |
| the program codec is the cause | `h264` | no SIGSEGV, but ~82 KB of output — the same defect, survivable |
| the resolution matters | `1280x720` | **3 of 4 crash**; the single early pass was luck, not a safe configuration |
| "BRIO as primary" is itself unsafe | BRIO primary + BRIO-IR secondary, 1080p | **PASS**, 5.39 MB |
| the preview branch is the trigger | `preview branch is encoding in hardware` present in every run | present in the passes too |
| CMA exhaustion | kernel CMA counters at failure | `6376 free of 8192`, failures are post-mortem `EINTR` |

## The fix

A capsfilter between `rgacompositor` and the encoder, carrying the session
geometry (the primary leg's own caps string). The aggregator can no longer
fixate below it; a graph that genuinely cannot reach it fails negotiation
cleanly.

`fallbackswitch` deliberately gets no such pin — it forwards the selected leg's
already-pinned caps and invents none of its own.

## Result

Paired control, same board, same session, minutes apart:

| build | runs of the crashing pairing | SIGSEGV | MPP timeout | `NRestarts` |
|---|---|---|---|---|
| packaged `2026.9.5` | 10 | **10** | 10 | grew every run |
| candidate | 9 | **0** | 0 | unchanged at 0 |

The working pairing is byte-unaffected (5.25–5.28 MB of TS across candidate
runs), single-source is unaffected (5.26 MB), and `stop` returns
`{"state":"idle"}` cleanly.

## What this does NOT fix

The pin removes the crash, not the composition. With it, the BRIO-primary
pairing still produces ~7.9 KB: `rgacompositor` refuses its first aggregate with
`sink_0 has no primary frame` (`gstrgacompositor.c:646`) because the deadline is
still collapsing to zero. `start` returns success and the session then yields
almost nothing, which is a silent black stream rather than a typed refusal.

Two follow-ups are named rather than attempted here:

1. **The aggregation deadline.** `force-live=true` plus a `latency` budget is the
   property pair that makes the deadline apply despite a failed latency query.
   `force-live` on this plugin is **`construct-only`**, and the engine sets
   properties after construction — attempting it raises
   `property 'force-live' of type 'GstRgaCompositor' is not writable` as a
   **panic** (`crates/cerastream-core/src/graph/properties.rs:70`), which kills
   the engine at `start` for every session including single-source. Measured, then
   reverted. Applying it needs construct-time property support in the realizer.
2. **`rgacompositor` refusing rather than waiting.** An aggregator subclass
   turning "my primary pad has no buffer at this deadline" into a fatal flow
   error is the deeper defect, and it lives in `gstreamer-rockchip`.

A third, incidental finding was that setting a non-writable GObject property
**panicked** instead of returning a typed error. The subsequent platform-neutral
[property-write guard](property-writes.md) closes that crash surface with distinct
read-only and construct-only errors. The quoted panic above is the historical
PR #186 reproduction, not current behavior. Construct-time support and the
aggregator deadline remain separate work.
