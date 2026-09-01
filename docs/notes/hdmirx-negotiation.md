# Note: RK3588 HDMI-RX capture negotiation — what the receiver offers, and which converter may take it

**Status:** decided and implemented (2026-09-01). The engine-side fix is the
identity-based converter selection described in `AGENTS.md` "RK3588 HDMI NORMALIZATION
PREFERS SAFE RGA3, FALLS BACK TO RGA2". Board evidence below was gathered on
DEV/validation builds; the released-artifact drill is **pending release drill**.

## Verdict: this was a REGRESSION, not an uncovered path

PR #116's RK3588 capture leg was correct and board-proven at full-rate 4K59.94 H.264
from an NV16 source on kernel **v7.1.7** (Sony FX3, 2026-08-14). The later **v7.2**
rebase exposed both RGA3 hardware cores as V4L2 M2M endpoints. GStreamer names the
FIRST discovered converter `v4l2convert` and every later one `v4l2videoNconvert`, so
exposing RGA3 silently moved the generic factory from RGA2 to RGA3-core0 with no
cerastream change at all. From that image forward the exact production leg failed:

```
ERROR v4l2allocator gst_v4l2_allocator_import_dmabuf: Got 1 dmabuf but needed 2
ERROR v4l2bufferpool gst_v4l2_buffer_pool_import_dmabuf: failed to import dmabuf
WARN  basesrc  <v4l2src0> error: streaming stopped, reason error (-5)
```

and the unmodified engine answered
`capture-source-unavailable: no capture input reached PLAYING (signal-less: /dev/video2)`
in 530 ms.

The deployed binary was `cerastream 2026.8.7+ecce192`, and `7e5a799` (PR #116) is an
ancestor of `v2026.8.7` — so the failure was observed WITH the earlier fix present, not
on a stale artifact.

## What the receiver offers, per chroma

`snps_hdmirx` is a DV-timings receiver: it carries whatever the cable carries, and it
advertises exactly one pixel format for it.

| HDMI feed from the camera | `VIDIOC_ENUM_FMT` on `/dev/hdmirx` | V4L2 planes | Chroma / depth as captured |
|---|---|---|---|
| YCbCr 4:2:2 10-bit (FX30/FX3 default 4K) | `NV16` only | 1 (contiguous) | 4:2:2, **8-bit** |
| YCbCr 4:2:2 8-bit (record settings set to 8-bit) | `NV16` only | 1 (contiguous) | 4:2:2, 8-bit |
| RGB 8-bit | not observed on this camera line at 4K | — | — |
| YCbCr 4:2:0 (any depth) | **never offered by the camera** | — | — |

Two consequences worth stating plainly, because both were guessed wrong before they
were measured:

- **The capture is 8-bit whatever the cable carries.** The driver's format enumeration
  at 3840×2160 contains exactly one entry, `NV16`, and `NV16` is an 8-bit 4:2:2 format.
  A 10-bit HDMI feed is therefore captured at 8-bit depth; there is no 10-bit V4L2
  format in the list to select. This is a receiver/driver limitation, not a cerastream
  policy, and nothing in the engine can widen it.
- **There is no camera-side 4:2:0 workaround on the FX30 line.** Sony support article
  #00058377 and the FX30/FX3 Help Guide (*HDMI Output Settings*, *Movie Settings*)
  separate internal recording compression from the HDMI feed: the record settings pick
  HDMI **depth** (8-bit or 10-bit), while HDMI **sampling stays 4:2:2 at both depths**,
  and the HDMI jack contract is YCbCr 4:2:2 or RGB 8-bit, never YCbCr 4:2:0. The
  planned "set the camera to 8-bit 4:2:0 and get NV12" experiment was abandoned because
  its premise is false; the bare probe correctly stayed `NV16` throughout the attempt.

So the FX30 "workaround" is that there is none to apply at the camera. The whole fix is
engine-side: pick a converter that can accept ONE contiguous NV16 dma-buf.

## Why RGA3 cannot take it, and RGA2 can

1. The upstream RGA3 driver advertises BOTH contiguous one-plane `NV16` and
   non-contiguous two-plane `NV16M` on its M2M input side. That is upstream code and
   deliberately so, per the upstream review discussion.
2. `gst-plugins-good`'s `v4l2convert` **unconditionally** prefers the non-contiguous
   variant when the selected device advertises it — through current master, with the
   gap acknowledged in-tree as
   `/* TODO Support passing N plane from 1 memory to MPLANE v4l2 format */`.
3. `snps_hdmirx` exports one contiguous dma-buf per frame (`n_mem=1`) and cannot
   satisfy a two-plane request. Hence `Got 1 dmabuf but needed 2`.

RGA2 does not advertise `NV16M` on that side, so the same leg through the RGA2 endpoint
negotiates the receiver's real offering and runs:

```
Desired format is 3840x2160, format NV16, nb planes 1
Got format of 3840x2160, format NV16, nb planes 1
caps = video/x-raw, format=(string)NV12, width=(int)3840, height=(int)2160
allocated 2 dmabuf buffers out of 2 requested
PIPELINE_EXIT=0
```

## The engine's rule

`resolve_preferred_converter_factory` (`crates/cerastream/src/engine/capture_converter.rs`
over the pure seam in `crates/cerastream-core/src/graph/device_selection.rs`) enumerates
the registered V4L2 converter factories ONCE per process, reads each factory's own
`device` property, takes the authoritative driver/card identity from `VIDIOC_QUERYCAP`,
and enumerates that endpoint's M2M **input** side (`VIDEO_OUTPUT_MPLANE`) with
`VIDIOC_ENUM_FMT`. It then prefers an `rga3*` card **only when that exact endpoint does
not advertise `NV16M`**, and otherwise resolves the exact card `rga2`.

Three details that are easy to get wrong:

- **The input side is `VIDEO_OUTPUT_MPLANE`.** Safety is a property of what the
  converter will ACCEPT. Enumerating the capture side answers the opposite question and
  could falsely authorize RGA3.
- **`/sys/class/video4linux/videoN/name` is not the discriminator.** On this image it
  reads `rockchip-rga` for BOTH endpoints, and GStreamer's `device-name` came back null
  in a standalone READY probe. Only `VIDIOC_QUERYCAP`'s `card` separates `rga3` from
  `rga2`; read driver and card from the same ioctl.
- **The fourcc is derived, not guessed.** `V4L2_PIX_FMT_NV16M = v4l2_fourcc('N','M','1','6')`
  — bytes `NM16`, little-endian `0x36314d4e`. Production spells it
  `u32::from_le_bytes(*b"NM16")` with a compile-time numeric assertion.

**RGA3 is NOT production-usable today, and this policy does not make it so.** On the
current v7.2 board RGA3 still advertises `NM16`, so the selector declines it and the
engine logs the RGA2 choice verbatim:

```
capture converter selected: factory=v4l2video1convert node=/dev/video1 \
  driver=rockchip-rga card=rga2 advertises_nv16m=false
```

The RGA3 arm is forward-compatibility only: the same binary promotes RGA3 automatically
if and when a kernel stops advertising `NM16` on its OUTPUT side. Do not read the
preference as a claim that RGA3 works.

## Alternatives investigated and ruled out

| Alternative | Why not |
|---|---|
| Reshape the one contiguous dma-buf into a genuine two-plane NV16M | Same-fd two-plane dma-buf is valid UAPI, but RGA3's `rga_buf_prepare()` ignores `data_offset` when deriving plane addresses, so both planes resolve to the same base and UV is corrupted. Needs a kernel patch plus ~250–500 lines of new buffer-reshaping code (GStreamer has no element for it), and buys nothing: NV16M and contiguous NV16 both map to `RGA3_COLOR_FMT_YUV422`. |
| Override GStreamer's non-contiguous preference | An exhaustive search of current GStreamer source found no property, environment variable, config key or extra-control lever. The lever does not exist. |
| Remove `NV16M` from RGA3's enumeration in the kernel | ~25–35 lines and technically feasible, but upstream affirms the two-plane design is intentional, so it is a permanent CeraLive-local carry. RGA3's advanced features (10-bit, rotation, FBCD, tiled) are `.features = 0` in this revision, so the carry protects no capability gain. |
| Hardcode `v4l2video1convert` | That literal is a property of THIS board's current `/dev/videoN` enumeration. A different board or image enumerates differently. The literal appears only in the regression fixture that models this enumeration, never in production code. |

## Status

Board-verified on DEV/validation builds: converter identities confirmed by
`v4l2-ctl --info` (`/dev/video0` = `rga3`, `/dev/video1` = `rga2`), RGA3's OUTPUT format
list contains `[11]: 'NM16'` while RGA2's does not, and the engine selects RGA2 as
logged above. Full 4K59.94 `streaming.start` reaches `{"state":"streaming"}` on the real
FX30 signal once the separately-fixed encoder bitrate property name is applied.

**Pending release drill.** None of the above has been re-run against RELEASED artifacts.
Do not promote these results to production-proven until that drill runs.

## Related

- `AGENTS.md` "RK3588 HDMI NORMALIZATION PREFERS SAFE RGA3, FALLS BACK TO RGA2" — the
  implementation contract.
- `AGENTS.md` "PREVIEW TEE vs. MPP ENCODER POOL" — a DIFFERENT RGA concern on the
  encoder side (it prevents the MPP encoder's fallback librga blit). Unchanged by this
  note and not to be conflated with capture-side converter selection.
- [`hardware-validation.md`](hardware-validation.md) — the per-board validation matrix.
- [`capture-leg-resilience.md`](capture-leg-resilience.md) §1 — what a leg that cannot
  negotiate reports to the operator.
