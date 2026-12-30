# Note: RK3588 HDMI-RX capture negotiation — what the receiver offers, and which converter may take it

**Status:** historical mainline-RGA3 diagnosis retained; converter policy superseded
by the media island. The engine requires READY-verified `rgaconvert` and fails
typed if it cannot activate. The V4L2 RGA2 compatibility path is retired on
[P7-CONVERTER](../media-island/ledger/phase7.md). Board evidence below is historical,
not evidence for a new island hardware pass — the island hardware pass exists
separately: the Orange Pi 5+ ran the same FX30 4K59.94 NV16 signal through
`rgaconvert` on `multi_rga` for 31 minutes in each codec on 2026-09-14
([`hardware-validation.md` §3.7](hardware-validation.md#37-media-island-campaign-2026-09-14--2026-09-20--the-rga2rga3-verdict-is-retired)).
The "RGA3 cannot take it, RGA2 can" verdict in this note describes the mainline
`rockchip-rga` driver only; on the island there is one `/dev/rga` and no per-core
selection in the engine.

## Current-format negotiation (2026-09-05) [EXISTS — board validation pending]

The shared runtime capture builder reads `VIDIOC_QUERY_DV_TIMINGS` for a current
lock, source dimensions and frame rate, and `VIDIOC_G_FMT` for pixel format,
field mode and color metadata. Auto,
explicit raw and HDMI selection preserve the driver-derived receiver identity.
USB raw capture is unchanged; enumeration ranges never authorize a direct import.

### Queried timings precede applied dimensions [EXISTS — portable regression tested]

`engine/capture.rs::build_capture_leg_spec` calls the node preflight before the
capture graph exists. At that point G_FMT describes the applied format, not the
detected source geometry. Requiring its dimensions to equal QUERY_DV_TIMINGS
prevented `v4l2src` from ever running the negotiation that applies those timings.
The reported Orange Pi 5+ observation was a locked 3840×2160p59.94 source while
G_DV_TIMINGS and G_FMT both retained the 640×480 default.

The preflight now uses queried width, height and rate for input caps. Merely
removing the mismatch refusal while returning G_FMT dimensions would still ask
the source for stale VGA caps. G_FMT remains the source of pixel format, field
mode and all four color fields; this change does not infer them from dimensions
or claim that their freshness across source changes has been hardware-validated.
The probe keeps its read-only, nonblocking open and existing format-layout
fallback. Stock `v4l2src` owns timing application during negotiation; cerastream
adds no timing SET ioctl. The subsequent bounded capture pipeline still must
deliver a sample to be considered playable.

Tests in `engine/capture/hdmirx/node.rs` inject only the query result and the
format-read closure. The stale-VGA/queried-4K59.94 test failed with
`NegotiationFailed` while the old equality gate was intact, then passed with the
fix and verified the actual builder's source caps. Negative controls preserve
`DvProbe::Unsupported` → `NegotiationFailed`, `DvProbe::NoSignal` → `NoSignal`,
unknown format-layout refusal, and the busy/no-signal/negotiation I/O mappings.
No receiver was opened for these tests; a physical start and 4K60 throughput
measurement remain hardware validation, not outcomes claimed by this fix.

| Current source | Decision |
|---|---|
| Progressive NV12, exact target geometry/rate, no transform | DMA-BUF direct import; no converter or rate element |
| NV12 needing scale/rate adaptation, crop or rotation | Keep RGA and the existing rate adapter |
| NV16 / BGR24 (`BGR3` fourcc, GStreamer `BGR`) | READY-verified `rgaconvert`; no pre-island fallback |
| NV24 / unsupported depth or color encoding | Typed `unsupported-format`: degraded with a playable peer, otherwise typed start refusal |
| Interlaced / sequential / alternate / single-field input | Typed `interlaced-unsupported` before converter activation |
| Unknown/ANY field mode | `negotiation_failed`, never assumed progressive |

The internal target explicitly carries transform properties, so a crop/rotation
request cannot take the native bypass. Current RPC Overrides exposes only
resolution/rate; this does not add crop/rotation controls to the wire.

All four V4L2 color fields (`colorspace`, `ycbcr_enc`, `xfer_func`, `quantization`)
are decoded for both G_FMT layouts and DEFAULT values resolved into explicit input
and output caps. BGR input uses the RGB matrix; NV12 output uses the selected YUV
matrix with matching primaries/transfer/range. DVI without color information
defaults to RGB/full-range. The ordinary checked property application sets these
caps. Output caps travel through the switch to the MPP encoder, whose existing
caps-to-VUI contract writes `prep:colorspace`, `prep:colorprim`, `prep:colortrc`,
`prep:range` (the fork's `docs/ENCODER-RUNTIME-CONTRACT.md`).

**An output RANGE is not a copy of the input range.** The input colorimetry
describes what the receiver delivers; the output colorimetry is a claim about what
the converter will WRITE. A YUV target carries the source range. An RGB target —
the composition SECONDARY leg's `BGRA`, the only RGB output caps this builder
emits — always declares `Range0_255`, because librga has no limited-range RGB
destination: `gst_mpp_rga_color_space()` answers `IM_RGB_FULL` for a full-range RGB
buffer and `-1` for every other RGB range, so a limited-range RGB destination names
no im2d mode at all. Reusing the source range there emitted `colorimetry=2:1:5:1`
from a limited-range BT.709 receiver and `rgaconvert` refused the caps outright on
an Orange Pi 5 Plus — `negotiated matrix or range is unsupported by librga CSC`,
`not-negotiated (-4)` — so the HDMI-RX worked as a composition PRIMARY and was
refused as a composition SECONDARY. That was defect F2.

**The fork DOES map both negotiated colorimetries into its im2d request, and it
constrains negotiation with them.** `rgaconvert` calls
`gst_mpp_rga_request_set_colorimetry()`, present in every release from
`1.14.4+ceralive.2` onward. Explicit caps are therefore the real negotiation
interface rather than transported metadata: an inexpressible pair is rejected, not
silently reinterpreted. This paragraph previously recorded the opposite as an open
follow-up; F2's board evidence above disproves it.

Declaring the right thing stays the engine's job either way. `1.14.4+ceralive.7`
(fork PR #42) replaces that fatal refusal with librga's default-matrix path plus a
counted `csc-fallback-frames` warning, so on a `.7` image the same wrong claim
degrades quietly instead of failing loudly — the caps must be CORRECT, not merely
non-fatal. No fictional GObject property is set and no end-to-end BGR pixel
correctness or hardware SPS/VUI result is claimed here. NV24 refusal is temporary
by design pending a separate vendor-librga effort; EDID advertisement cannot
enable the missing converter capability.

SOURCE_CHANGE subscriptions are retained per receiver in the existing rebind
context. The reconcile tick emits the typed `source-changed` capture cause,
tears down via `degrade_capture_leg`, and reuses the existing generation-checked,
unlocked probe/rejoin path. A new source event resets that receiver's retry budget.
The bus-error router checks pending source events before surfacing raw errors.
Rebuild reads fresh G_FMT, including color-only changes, and publishes the actual
typed refusal if the new mode is unsupported. Subscription/read failures are
logged; explicit event recovery requires a driver providing the event interface.

**Limits: 8-bit depth only; SDR only; no HDCP support on mainline.** A protected
source never locks and reports generic no-signal; the driver exposes no distinct
`hdcp-protected` reason. No software `deinterlace` path exists, even under the debug
pixel-policy override. IEP2 or any other hardware deinterlacer is a separate owner
decision. Tests in `engine/tests/hdmirx_formats.rs` prove mock-node negotiation,
graph topology, real caps property writes and switch-to-encoder-sink delivery,
plus source-event rebind without changing the registry; physical pixels remain
board-gated.

## Historical verdict: this was a REGRESSION, not an uncovered path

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

## Historical V4L2 path: why RGA3 could not take it, and RGA2 could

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

## Historical mainline rule and the island replacement

The former selector enumerated RGA3's M2M input formats and rejected an endpoint that
advertised NV16M. That guard is now deleted: it protected the mainline RGA3 driver,
while the island target is `multi_rga` behind librga and does not carry that bug.

Current selection runs `preflight_element` on `rgaconvert`; the NULL→READY
transition executes the plugin's `/dev/rga` version trial. On failure, it
reports `no_silicon_converter` and never emits a software `videoconvert` graph.
V4L2 converter factory enumeration and identity ioctls are deleted, not relocated.

### Fixture impact

Phase 7 brings whole-program RK3588 templates onto the same declared converter
path. Only RK3588 snapshots are refreshed; their old device identities are now
explicit test inputs rather than production defaults. The SRT refresh separately
replaces `decodebin` with demux/video/AAC decoding, as authorized in P7-SHAPES.
The [shape catalog](../PIPELINES.md) is generated and drift-tested. Runtime refusal
is locked by `refuses_capture_when_island_converter_is_absent` and
`refuses_software_converter_on_rk3588`; other-platform fixtures remain byte-frozen.

The historical guard depended on three details:

- **The input side is `VIDEO_OUTPUT_MPLANE`.** Safety is a property of what the
  converter will ACCEPT. Enumerating the capture side answers the opposite question and
  could falsely authorize RGA3.
- **`/sys/class/video4linux/videoN/name` is not the discriminator.** On this image it
  reads `rockchip-rga` for BOTH endpoints, and GStreamer's `device-name` came back null
  in a standalone READY probe. Only `VIDIOC_QUERYCAP`'s `card` separates `rga3` from
  `rga2`; read driver and card from the same ioctl.
- **The fourcc was derived, not guessed.** `V4L2_PIX_FMT_NV16M =
  v4l2_fourcc('N','M','1','6')` — bytes `NM16`, little-endian `0x36314d4e`.

On the pre-island v7.2 image RGA3 advertised `NM16`, so the former selector declined
it and logged the RGA2 choice verbatim:

```
capture converter selected: factory=v4l2video1convert node=/dev/video1 \
  driver=rockchip-rga card=rga2
```

Neither that direct-RGA3 promotion arm nor the pre-flip RGA2 compatibility path
exists in the island-only engine. `multi_rga` owns the cores behind `rgaconvert`.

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

- [RK3588 capture normalization](../agents/rk3588-capture-normalization-requires-the-island.md#rk3588-capture-normalization-requires-the-island-exists) — the
  implementation contract.
- [Preview tee versus MPP encoder pool](../agents/preview-tee-vs-mpp-encoder-pool-rk3588-librga-stride-pad-202.md#preview-tee-vs-mpp-encoder-pool-rk3588-librga-stride-pad-2026-07-27-exists) — a DIFFERENT RGA concern on the
  encoder side (it prevents the MPP encoder's fallback librga blit). Unchanged by this
  note and not to be conflated with capture-side converter selection.
- [`hardware-validation.md`](hardware-validation.md) — the per-board validation matrix.
- [`capture-leg-resilience.md`](capture-leg-resilience.md) §1 — what a leg that cannot
  negotiate reports to the operator.
