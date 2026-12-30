# RK3588 dual-core encode — the `auto_tile` verdict

**Decision (2026-08-07, user):** **NO GStreamer plugin change ships in this plan.**
`auto_tile` is answered with this written verdict and nothing else — no fork, no
patch, no rebuild, no packaging change, no `versions.yaml` bump. Section (d) states
the decision and its boundary in full.

**Status:** `[EXISTS]` — verdict recorded. Zero code, zero packaging, zero image
change. This note is where a *future* effort would start, not a work order.

---

## Why the question exists

RK3588 carries **two** VEPU580 (`rkvenc`) hardware encoder cores. cerastream drives
**one** encode session on this board: `crates/cerastream-hal/src/profiles/rk3588.rs`
selects `mpph265enc` (H.265) or `mpph264enc` (H.264) — one element, one session, for
the whole program graph. So the operator-facing question is:

> Does that single live encode session use both cores — and if not, can we make it?

**The answer, in one paragraph.** Multi-session work is already balanced across both
cores by the vendor kernel with zero userspace action (a.2). A *single* session can
also reach both cores, by either of two mechanisms (a.4) — and per the MPP
maintainer, **the choice between them is a latency trade, not a throughput trade**
(a.5): with `auto_tile` on, both cores split one frame; with it off, the two cores
work on consecutive frames instead and *total speed is unchanged*. The GStreamer
element the device actually installs cannot request `auto_tile` at all — the property
does not exist in the shipped binary (b). So the realistic prize is **per-frame encode
latency, of an unmeasured size**, not throughput — which is why this closes as a
verdict rather than a work item.

---

## (a) Verified facts

Every claim is anchored to a primary source pinned at an immutable commit, and every
quote below was re-fetched and re-verified from the raw source (or the GitHub comments
API) while writing this note — not carried over from memory or from a summary.

Short commit handles used throughout:

| Handle | Full ref |
|---|---|
| `mpp@8f922ed` | `rockchip-linux/mpp` @ `8f922ed34d240d71788613a327b7c2da8d35134f` |
| `armbian-rk@5280f9b` | `armbian/linux-rockchip` (`rk-6.1-rkr5.1`) @ `5280f9b4336199c4025c8eed894d2b4e2268dcc6` — **the vendor 6.1 kernel family the device image ships** |
| `gst-rk@c3c51a1` | `Fruit-Pi/gstreamer-rockchip` @ `c3c51a1d71b5c228352cc3588943bfd9e1c4f2a1` |

### a.1 — Two encoder cores behind one task queue

RK3588 exposes two `rkvenc` core devices behind a single MPP task queue (they surface
at runtime as `fdbd0000.rkvenc-core` and `fdbe0000.rkvenc-core`). The driver's own
core bookkeeping — an idle bitmap indexed to `queue->core_id_max` — is quoted in a.2.

### a.2 — Multi-session balancing already works today, with zero userspace action

The vendor driver dispatches **per task**, picking the first idle core out of a
bitmap:

```c
/* armbian-rk@5280f9b — drivers/video/rockchip/mpp/mpp_rkvenc2.c:1154-1177 */
core_idle = queue->core_idle;
...
core_id = find_first_bit(&core_idle, core_id_max + 1);
...
clear_bit(core_id, &queue->core_idle);
mpp_task->mpp = queue->cores[core_id];
mpp_task->core_id = core_id;
```

and returns the core to the idle set when the task completes:

```c
/* armbian-rk@5280f9b — drivers/video/rockchip/mpp/mpp_rkvenc2.c:1724-1725 */
core_idle = queue->core_idle;
set_bit(mpp->core_id, &queue->core_idle);
```

**This is the single most important fact in this note.** Placement is decided per
*task*, not per session, so **concurrent encode sessions are already spread across
both cores** — nothing in cerastream, in MPP userspace, or in the GStreamer plugin has
to ask for it. If a future device workload is "more than one encode at a time", the
second core is already reachable and `auto_tile` is irrelevant to that case.

Rockchip states the same thing from the other direction, describing what is lost when
a patch forces single-core placement:

> "The performance limitation introduced by this patch comes from restricting each
> session to use only a single core. … Therefore, in scenarios such as 16-channel
> 1080p decoding, there will be almost no performance loss, **as these tasks would
> originally be automatically distributed across two cores.**"
> — `chencl9410`, `rockchip-linux/mpp` issue **#560** comment `2507548235`, 2024-11-29

(Read that citation carefully — see the provenance warning in a.6. Issue #560 is
titled *"4G limit on an 8G board"*; the comment is about the cost of a **proposed
IOVA workaround patch**, not about MPP's default behaviour.)

**Observability corollary.** `/proc/mpp_service/load` reports **one row per physical
core** — the proc handler iterates `queue->cores[j]` — so per-core encoder utilisation
is directly measurable on the vendor kernel rather than inferred
(`drivers/video/rockchip/mpp/mpp_service.c`, and see `mpp_common.c` for the
`load` vs `utilization` distinction and the `load_interval` gate that must be set
before sampling starts).

### a.3 — There is NO session→core affinity API

A session selects an RKVENC *client type* at init; the per-task scheduler in a.2 then
resolves and overrides the device when the task is actually placed.

A search of MPP's **public** interface at `mpp@8f922ed` — `inc/rk_venc_cfg.h`,
`inc/rk_venc_cmd.h`, `inc/rk_mpi_cmd.h`, and the config registry
`mpp/base/mpp_enc_cfg.c` — found **no** core-pinning control: no `core_id` config key,
no `base:core_id`, no `MPP_ENC_*CORE*` command. The encoder command set runs
`MPP_ENC_SET_CFG` / `MPP_ENC_GET_CFG` / `MPP_ENC_SET_SPLIT` / `MPP_ENC_GET_SPLIT` …
`MPP_ENC_CMD_END` with nothing core-related among them.

This is a **scoped negative finding** over those four files at that commit — it is
evidence that no public API exists, not proof that no proprietary SDK extension does.
For our purposes the practical conclusion holds: *"put this stream on core 1"* is not
something we can ask for. The only available lever is **how many parallel tasks the
encode produces**, which is what a.4 is about.

### a.4 — One session reaches both cores by exactly two mechanisms

| Mechanism | What runs in parallel | How it is requested |
|---|---|---|
| **Frame-parallel** | two *different* frames, one per core | MPP grants two input task slots when initialised for non-blocking/async input; the GStreamer element's `max-pending` property is the corresponding userspace depth knob |
| **Tile-parallel** | *one* frame, split left/right across both cores | `h265:auto_tile = 1` — **HEVC only** |

`auto_tile` is a real `MppEncCfg` entry — a named config key pushed through the normal
encoder-config API, **not** an environment variable and **not** a kernel parameter:

```c
mpp_enc_cfg_set_s32(cfg, "h265:auto_tile", 1);
mpi->control(ctx, MPP_ENC_SET_CFG, cfg);
```

Rockchip's own English developer guide documents it verbatim:

> ```
> | h265:auto_tile | S32 | RK_S32 | Indicates auto tile encoding enable flag. When enabled, the encoder automatically splits tiles by core count for each frame. |
> ```
> — `mpp@8f922ed` `doc/Rockchip_Developer_Guide_MPP_EN.md:735`

and the MPP maintainer confirmed the mechanism in issue **#790** (titled
*"4k分辨率视频，分别用rk3588编码…"* — a user asking why RK3588's 4K HEVC output
software-decodes at half speed on a PC, having noticed each frame is split into two
slices):

> 是不是把编码器的 auto_tile 开起来了，因为编码器核是双核的，为了利用满硬件，会分左右两个 tile 来编码
> 关掉 auto_tile 之后，只有大于 4K 的图像才会分 tile
>
> *("Perhaps the encoder's auto_tile is enabled — because the encoder cores are dual-core,
> to fully use the hardware it splits into left and right tiles to encode. With auto_tile
> turned off, only images larger than 4K get tiled.")*
> — `HermanChen`, `rockchip-linux/mpp` issue **#790** comment `2683651891`, 2025-02-26

The key is registered under the H.265 config struct and nowhere else:

```c
/* mpp@8f922ed — mpp/base/mpp_enc_cfg.c:181, inside the h265 STRUCT_START block */
ENTRY(prefix, s32,  rk_s32,     auto_tile,              FLAG_INCR,                          h265, auto_tile); \
```

Two things this is therefore **not**:

- **It is HEVC-only.** There is no `h264:auto_tile`. An H.264 program stream cannot be
  tile-split this way. cerastream's RK3588 profile offers both codecs; only the H.265
  path could ever benefit.
- **`MPP_ENC_SET_SPLIT` / the `split:*` keys are slice splitting for low-delay packet
  output, not core selection.** Do not conflate them.

**Value semantics.** The guide calls `auto_tile` an "enable flag" but does **not**
literally document `0 = off / 1 = on`; the implementation establishes zero-vs-nonzero
(see the code in a.5). Treat `1` as the conventional enable.

### a.5 — Tiling is a LATENCY trade, not a throughput trade

This is the fact that decides the verdict, and it comes from the same maintainer, two
days later in the same thread:

> 关 auto_tile 副作用就是帧延迟会大，原来一帧是双核一起编码，现在就一个核在编码，另一个核编码下一帧，**总速度不变**
>
> *("The side effect of turning auto_tile off is that frame latency increases: previously
> one frame was encoded by both cores together, now one core encodes [this frame] and the
> other core encodes the next frame — **total speed is unchanged**.")*
> — `HermanChen`, `rockchip-linux/mpp` issue **#790** comment `2690047032`, 2025-02-28

He also notes in the same comment that several of these are internal switches whose
defaults differ per SDK environment and are undocumented — which is precisely why the
shipped-artefact inspection in (b) is the only trustworthy statement about *our* stack.

So the two mechanisms in a.4 are not "one core vs two cores". They are **both cores on
one frame** versus **both cores on consecutive frames**. Per Rockchip, aggregate
throughput is the same either way; what `auto_tile` buys is lower **per-frame encode
latency**. Any future justification for this work must be a latency argument, and it
must be measured.

### a.6 — Width > 4096 auto-tiles; our resolution does not

MPP's HEVC parameter-set builder picks a default tile-column count from frame width:

```c
/* mpp@8f922ed — mpp/codec/enc/h265/h265e_ps.c:469-483 */
/* check tile support on rk3566 and rk3568 */
if (soc_type == ROCKCHIP_SOC_RK3566 || soc_type == ROCKCHIP_SOC_RK3568) {
    pps->m_nNumTileColumnsMinus1 = (sps->m_picWidthInLumaSamples - 1) / 1920 ;
} else if (soc_type == ROCKCHIP_SOC_RK3588) {
    if (sps->m_picWidthInLumaSamples > 8192) {
        /* 4 tile for over 8k encoding */
        pps->m_nNumTileColumnsMinus1 = 3;
    } else if (sps->m_picWidthInLumaSamples > 4096) {
        /* 2 tile for 4k ~ 8k encoding */
        pps->m_nNumTileColumnsMinus1 = 1;
    } else {
        /* 1 tile for less 4k encoding and use 2 tile on auto tile enabled */
        pps->m_nNumTileColumnsMinus1 = codec->auto_tile ? 1 : 0;
    }
}
```

| Frame width (RK3588) | Default tile columns |
|---|---|
| `≤ 4096` — includes 1920×1080 **and** 3840×2160 UHD, and exactly 4096 | **1**, or **2** if `auto_tile` is set |
| `> 4096` … `≤ 8192` — includes 7680-wide "8K" | **2**, automatically, regardless of `auto_tile` |
| `> 8192` | **4** |

Three consequences worth stating plainly:

1. **4K UHD does *not* imply dual-core same-frame encoding.** 3840 < 4096, so UHD gets
   one tile by default exactly as 1080p does. The intuition "4K must already be using
   both cores" is wrong.
2. The `> 8192` four-tile path must **not** be read as four cores — RK3588 has two
   encoder cores (a.1). Tiles and cores are different counts.
3. cerastream's shipped RK3588 H.265 encoder is pinned to `width = 1920`,
   `height = 1080` (`crates/cerastream-hal/src/profiles/rk3588.rs` — the RK3588 profile
   scales inside the encoder and has an empty `convert_chain`). **1920 ≤ 4096 ⇒ one
   tile ⇒ one core per frame.** That is the factual baseline for the device as it ships.

### a.7 — Throughput: what is actually sourced, and what is not

Every number here is either attributed or explicitly **UNCONFIRMED**. **No expected
speedup is asserted anywhere in this note.**

| Number | Status | Provenance |
|---|---|---|
| Turning `auto_tile` off raises frame latency but leaves **total speed unchanged** | **cited, qualitative, maintainer** | `HermanChen`, mpp#790 comment `2690047032` (verified via GitHub comments API) |
| Forcing every session onto one core removes the combined two-core frame rate; "almost no performance loss" for 16-channel 1080p; "the main impact … single-stream 8K encoding, where the maximum frame rate will be halved" | **cited, qualitative — but read the provenance note below** | `chencl9410`, mpp#560 comment `2507548235` (verified via API) |
| RK3588 encodes H.264/H.265 "through 8K@30" | **cited, platform-level** | Rockchip RK3588 Datasheet V1.9 (2024-12-12) |
| A per-VEPU580 (per-core) throughput figure | **does not exist publicly** | the datasheet publishes none and does not label 8K@30 "two-core" |
| Full-chip H.264/HEVC "4K@120 or 1080p@480" | **cited, platform-level, third-party** | Jellyfin RKMPP hardware-acceleration guide — a deployment guide's platform figure, **not** a Rockchip per-core specification |
| Single-core "4K@60" | **UNCONFIRMED** | appears in mpp#790 only as the *asker's question* ("单核支持4k 60fps编码吧？"), never as an answer |
| Derived single-core "8K@15" | **UNCONFIRMED** | arithmetic on an unsourced number |
| Expected `auto_tile` latency gain at **1080p** on this stack | **UNCONFIRMED** | nobody has published it |
| Expected `auto_tile` gain at **4K** on this stack | **UNCONFIRMED** | nobody has published it |
| Whether the shipped element initialises MPP for non-blocking input (the precondition for frame-parallel, a.4) | **UNCONFIRMED — undeterminable from the artefact** | it is a `control()` opcode, not a string, and the shipped `.so` is stripped (b.4) |

> **Provenance warning on mpp#560.** The issue is titled **"4G limit on an 8G board"**
> and is about an IOVA/DMA addressing limit; the quoted comment describes the
> performance cost of a **proposed workaround patch** that would restrict each session
> to a single core. It is *not* a statement about MPP's default scheduling, and it must
> never be cited as "Rockchip says single-core halves performance" without that frame.
> An earlier research pass in this project mis-summarised it; the wording above is the
> corrected, API-verified version.

The two qualitative vendor statements together point *away* from a throughput win at
our resolution: aggregate speed is unchanged either way (a.5), and the halving story
is explicitly about maximum single-stream **8K**, with 1080p workloads described as
losing almost nothing. A future effort must **measure latency**, not extrapolate
throughput.

---

## (b) What the SHIPPED plugin actually contains — deterministic inspection

This section is a reproducible artefact check, not a recollection. The `.deb` was
downloaded **fresh** from its pinned URL, its SHA-256 was **enforced by comparison**
against the image pin (not merely printed), and the extracted library was inspected
with recorded commands, tool versions and exit codes. No cached or locally-present
copy was used or substituted at any point, and nothing under
`image-building-pipeline/` was written — the manifest was read, and only read.

### b.1 — The pin (read-only source of truth)

Read from `image-building-pipeline/v2/manifests/rk3588-userspace-deb-versions.txt`,
row `gstreamer1.0-rockchip1`:

- **URL:** `https://radxa-repo.github.io/rk3588s2-bookworm/pool/main/g/gstreamer1.0-rockchip/gstreamer1.0-rockchip1_1.14-4_arm64.deb`
- **Expected SHA-256:** `e0db29effa6643017295596cceb035d281822c72f99813b9338cf0357f9af16f`

### b.2 — Tool versions (inspection host)

| tool | version | exit |
|---|---|---|
| `curl` | 8.21.0 (OpenSSL/3.6.3) | 0 |
| `sha256sum` | GNU coreutils 9.11 | 0 |
| `dpkg-deb` | Debian dpkg-deb 1.23.7 | 0 |
| `strings` | GNU Binutils 2.47 | 0 |
| `objdump` | GNU Binutils 2.47 | 0 |
| `grep` | GNU grep 3.12 | 0 |

Host `Linux 7.1.6 x86_64`, 2026-08-09T17:21:24Z. The `.deb` is `arm64`; nothing is
executed, only unpacked and read, so the arch difference does not affect the result.

### b.3 — Commands and exit codes, verbatim

```console
$ curl -fL -o plugin.deb "https://radxa-repo.github.io/rk3588s2-bookworm/pool/main/g/gstreamer1.0-rockchip/gstreamer1.0-rockchip1_1.14-4_arm64.deb"
http_code=200 size=64880
curl exit=0                                   # attempt 1 of a bounded 3; no retry needed

$ sha256sum plugin.deb
e0db29effa6643017295596cceb035d281822c72f99813b9338cf0357f9af16f  plugin.deb
sha256sum exit=0

$ echo "e0db29effa6643017295596cceb035d281822c72f99813b9338cf0357f9af16f  plugin.deb" | sha256sum -c -
plugin.deb: OK
sha256sum -c exit=0                           # PIN ENFORCED — downloaded == manifest

$ dpkg-deb -x plugin.deb x
dpkg-deb exit=0

$ strings x/usr/lib/aarch64-linux-gnu/gstreamer-1.0/libgstrockchipmpp.so > plugin.strings
strings exit=0                                # 863 lines

$ grep -iE 'auto.?tile|tile' < plugin.strings > tile-strings.txt
grep exit=1                                   # ← NO MATCHES. tile-strings.txt is EMPTY (0 lines)
```

The property-search step is status-normalised (`test $s -eq 0 || test $s -eq 1`)
because *either* search outcome is a valid finding; the normalised gate exits **0**.

> **Which outcome occurred: `grep` exited 1 — NO MATCHES.** The shipped
> `libgstrockchipmpp.so` contains no `auto-tile`, no `auto_tile`, and **not one
> occurrence of the substring `tile` in any case** anywhere in its string table.
> A follow-up search for `core|affinit|split|slice` returns nothing but GLib's own
> `gst_core_error_quark`.

### b.4 — What was inspected

| | |
|---|---|
| Package | `gstreamer1.0-rockchip1` **1.14-4**, `arm64`, `Installed-Size: 348` |
| Source / upstream | `gstreamer1.0-rockchip`, homepage `github.com/rockchip-linux/gstreamer-rockchip` |
| Maintainer | Jeffy Chen `<jeffy.chen@rock-chips.com>` |
| Archive member timestamps | **2021-05-19** — the shipped build long predates the RK3588-era `auto_tile` discussion (2025) |
| `dpkg-deb -c` `.so` members | `./usr/lib/aarch64-linux-gnu/gstreamer-1.0/libgstkmssrc.so`, `libgstrkximage.so`, **`libgstrockchipmpp.so`** |
| **Inspected `.so` (member path)** | **`./usr/lib/aarch64-linux-gnu/gstreamer-1.0/libgstrockchipmpp.so`** |
| Inspected `.so` SHA-256 | `6070c2dd8cc8ad2db8209ffafa1d5a902b70580e537dd27e2a6780efd30b8f1a` |
| ELF | `ELF 64-bit LSB shared object, ARM aarch64, BuildID cd96dc9c…, **stripped**` |
| Elements provided | `mppjpegdec`, `mppvideodec`, `mppjpegenc`, `mpph264enc`, `mpph265enc`, `mppvp8enc`, `mppalphadecodebin` |

### b.5 — `objdump`: the MppEncCfg API is already linked and called

```console
$ objdump -p x/usr/lib/aarch64-linux-gnu/gstreamer-1.0/libgstrockchipmpp.so | grep -E 'NEEDED|SONAME'
  NEEDED   librockchip_mpp.so.1
  NEEDED   librga.so.2
  …        (gstreamer / gobject / glib / libc)
  SONAME   libgstrockchipmpp.so
objdump exit=0

$ objdump -T <so> | grep UND | grep -iE 'mpp_enc|mpp_cfg'
  *UND*  mpp_enc_cfg_init
  *UND*  mpp_enc_cfg_set_s32
  *UND*  mpp_enc_cfg_set_u32
  *UND*  mpp_enc_cfg_deinit
objdump exit=0
```

This is the load-bearing detail for feasibility: **the shipped plugin already links
`librockchip_mpp.so.1` and already calls `mpp_enc_cfg_set_s32`** — the exact API
`h265:auto_tile` is set through (a.4). The gap is a missing **call site**, not a
missing API, a missing library, or an ABI mismatch. No symbol containing `core`,
`affinity` or `tile` appears in the undefined-symbol set.

### b.6 — Completeness of the negative finding

An absence claim is only worth what the search behind it could have found. The same
`plugin.strings` was mined for both `MppEncCfg` key literals and GObject-property-shaped
literals, to show the search *would* have surfaced an `auto-tile` property had one
existed.

**Every `MppEncCfg` key literal in the shipped binary** (`grep -nE '^[a-z0-9_]+:[a-z0-9_]+$'`,
exit 0):

```
prep:hor_stride  prep:ver_stride  prep:format  prep:width  prep:height
rc:fps_in_flex  rc:fps_in_num  rc:fps_in_denorm  rc:fps_out_flex  rc:fps_out_num
rc:fps_out_denorm  rc:gop  rc:max_reenc_times  rc:mode  rc:bps_target  rc:bps_max
rc:bps_min  rc:qp_init  rc:qp_min  rc:qp_max  rc:qp_min_i  rc:qp_max_i  rc:qp_ip
h264:profile  h264:level  h264:trans8x8  h264:cabac_en  h264:cabac_idc
jpeg:q_factor  jpeg:qf_min  jpeg:qf_max  vp8:disable_ivf
```

**The shipped binary contains no `h265:` key of any kind.** Its H.265 element
configures only the shared `prep:*` / `rc:*` keys, so `h265:auto_tile` has not even
got a sibling call to sit beside.

**Installed GObject properties**, recovered from the same string table: the base class
`GstMppEnc` installs `max-pending`, `header-mode`, `sei-mode`, `rc-mode`, `rotation`,
`gop`, `max-reenc`, `bps` / `bps-min` / `bps-max`, `zero-copy-pkt`, `width`, `height`.
`GstMppH264Enc` adds `profile`, `level`, `qp-init`, `qp-min`, `qp-max`, `qp-min-i`,
`qp-max-i`, `qp-delta-ip`. **`GstMppH265Enc` in this build adds no codec-specific
property at all** — it has `set_property` / `get_property` entry points and installs
nothing beyond the base set.

### b.7 — Cross-check against upstream source (and a vintage difference worth knowing)

The upstream tree `gst-rk@c3c51a1` was fetched and read directly to confirm the binary
finding is not an artefact of stripping. Verified at that commit:

- `gst/rockchipmpp/gstmppenc.c` — property enum at **lines 85-101**
  (`PROP_HEADER_MODE`, `PROP_RC_MODE`, `PROP_ROTATION`, `PROP_SEI_MODE`, `PROP_GOP`,
  `PROP_MAX_REENC`, `PROP_BPS`, `PROP_BPS_MIN`, `PROP_BPS_MAX`, `PROP_WIDTH`,
  `PROP_HEIGHT`, `PROP_ZERO_COPY_PKT`, `PROP_LAST`); property installation at
  **lines 1173-1249**; the `MppEncCfg` application sites at **lines 364-387**
  (`rc:*`) and **658-674** (`prep:*`, `rc:fps_*`).
  `grep -in 'tile' gstmppenc.c` → **exit 1, no matches.**
- `gst/rockchipmpp/gstmpph265enc.c` — installs `qp-init` / `qp-min` / `qp-max` /
  `qp-max-step` and sets `h265:qp_init`, `h265:qp_max`, `h265:qp_min`, `h265:qp_step`.
  **No `tile` match, and no `h265:auto_tile`.**

> Two corrections to earlier notes in this project, recorded so they are not repeated:
> the property enum is at `gstmppenc.c:85-101` and the install block at `:1173-1249`
> at commit `c3c51a1` — **not** `:57-76` / `:282-333`, which an earlier research pass
> reported. The conclusion is unchanged (no `auto-tile` in either range or anywhere in
> the file); only the line references were wrong.

**Vintage difference.** The upstream snapshot *does* set `h265:*` QP keys, while the
shipped 1.14-4 binary sets none — so the 2021-dated `.deb` we install is an **older
snapshot than `gst-rk@c3c51a1`**, not the same code. This matters for (c): a patch
authored against current upstream does not drop onto the shipped build unchanged.
**Both vintages lack `auto_tile` entirely**, which is the finding that survives.

### b.8 — Inspection verdict

> The `gstreamer1.0-rockchip1` 1.14-4 build the device image installs **cannot**
> enable `h265:auto_tile`. The property does not exist, the config key is never set,
> and its H.265 element sets no `h265:*` key at all — while the `MppEncCfg` plumbing
> such a call would need is already present, linked, and in use. Single-frame
> dual-core HEVC encode is therefore **not reachable by configuration** on the shipped
> stack; it requires a plugin change.

---

## (c) Feasibility spec — IF a future effort decides to pursue this

Nothing here is scheduled. It exists so a future effort need not re-derive the shape
of the work. It is deliberately written as constraints and gates, not as a plan.

### c.1 — Where the patch goes (plugin side)

Two small edits, in the file the shipped binary itself reports building from:

1. **Property** — `gst/rockchipmpp/gstmppenc.c`: add `PROP_AUTO_TILE` to the enum
   (`:85-101` at `gst-rk@c3c51a1`) and a matching `g_object_class_install_property`
   in the install block (`:1173-1249`), with `set_property` / `get_property` arms.
2. **Config application** — add the one call
   `mpp_enc_cfg_set_s32(cfg, "h265:auto_tile", <value>)` beside the existing key
   pushes, **gated to the H.265 element** since the key is HEVC-only (a.4).
   `gstmpph265enc.c` is the natural gate point — upstream it already owns the
   `h265:*` key writes.

Nothing else changes: `mpp_enc_cfg_set_s32` is already imported by the binary (b.5),
so this adds no dependency, no new symbol, no ABI surface.

Mind the vintage gap from b.7: the patch must be authored against **whatever tree the
shipped `.deb` is actually built from**, not assumed to apply to the 2021 snapshot as
written for current upstream.

### c.2 — Where the patch goes (cerastream side): exactly one line

cerastream addresses encoder configuration through `EncoderSpec.static_properties`, a
`&[(property, value)]` list per platform profile. Enabling the new property on RK3588
H.265 is **one tuple** in
`crates/cerastream-hal/src/profiles/rk3588.rs::h265_encoder()`, beside the existing
`("zero-copy-pkt", "0")`, `("qp-max", "51")`, `("gop", "120")`, `("width", "1920")`,
`("height", "1080")`. No graph, IPC, config, or bindings change is implied — the same
profile-only boundary the platform-extension guarantee already relies on.

**Ordering constraint:** the cerastream line is inert — and GLib will warn about an
unknown property — until the patched plugin is actually on the device. Plugin first,
profile second, never the reverse.

### c.3 — Packaging route

The shipped plugin comes from the **radxa** `rk3588s2-bookworm` pool, pinned by URL +
SHA-256 in `image-building-pipeline/v2/manifests/rk3588-userspace-deb-versions.txt`,
and it is the *proven, ABI-matched* partner of `librga2` 2.2.0-1 and tsukumijima MPP
1.5.0-1 — the manifest says so in as many words ("the exact combination proven to
register the MPP encoders"). That constrains the options:

| Route | Shape | Verdict |
|---|---|---|
| **A — upstream it** | get `auto-tile` into `rockchip-linux/gstreamer-rockchip`, wait for a radxa rebuild | zero maintenance for us, unbounded latency, no control over timing. Worth opening regardless of which route ships. |
| **B — patched `.deb` replacing the pinned one** | fork, rebuild `gstreamer1.0-rockchip1`, republish, repin the manifest | breaks an empirically-proven pin and moves the ABI-match burden for the **whole** plugin (decoders included) onto us. Highest blast radius. |
| **C — source-built plugin shipped inside the cerastream `.deb`** | build the patched element, install it to the GStreamer system plugin dir from our own package | **the precedent route** — exactly what [`gst-plugins-packaging.md`](gst-plugins-packaging.md) already does for `fallbackswitch`: build from source, ship the `.so` in the cerastream `.deb`, install to `/usr/lib/aarch64-linux-gnu/gstreamer-1.0/`, no `GST_PLUGIN_PATH` override, pin the source revision in `versions.yaml`. |

Route **C** inherits that note's honesty clause verbatim: a vendored `.so` means **we**
own its security and ABI updates, and any GStreamer or MPP bump on the device must be
matched by a rebuilt plugin in a new cerastream `.deb`.

It also inherits a complication `fallbackswitch` does not have. `fallbackswitch` is a
plugin bookworm simply lacks, so bundling it collides with nothing. A patched
`libgstrockchipmpp.so` would **shadow or conflict with the apt-installed
`gstreamer1.0-rockchip1`** — two plugin files claiming the same element names in one
registry. Any Route-C attempt must first settle that collision explicitly (distinct
plugin filename *and* distinct element names, or a genuine package replacement) and
must state what happens when apt upgrades the radxa package underneath us. **This is
the hardest unresolved question in the route, and it is left unresolved here on
purpose.**

### c.4 — Expected gain, and the measurement that must come first

**UNCONFIRMED.** No source measures `auto_tile` on RK3588 at the resolutions we
encode, on our plugin/MPP/kernel combination. See a.7 for the full accounting.

Three facts should temper expectations before anyone budgets time:

- **It is a latency lever, not a throughput lever.** Per the MPP maintainer, total
  speed is unchanged with `auto_tile` off — the second core simply works on the next
  frame instead (a.5). Anyone pitching this as "we'd double encoder throughput" is
  contradicting the vendor.
- **Our resolution is the least favourable case.** We encode 1080p (a.6.3); the only
  quantitative-ish vendor statement puts the single-core penalty at maximum
  single-stream **8K** and describes 1080p workloads as losing almost nothing (a.7).
- **The encoder is not the board's bottleneck.** [`perf-register.md`](perf-register.md)
  measures the MPP hardware H.265 encoder src pad at **2.53 %** CPU and the MPP encoder
  worker at **0.53 %** in steady state, against a 28.5 % process total dominated by
  source synthesis.

A future effort must therefore begin with a **measurement**, not an implementation:
patch a plugin locally, set `load_interval` and read the per-core rows of
`/proc/mpp_service/load` (a.2) with `auto_tile` off vs on at the target resolution,
and report **per-frame encode latency** plus encode headroom. **Both cores lighting up
is not a result** — a latency delta is. If there is no meaningful delta at 1080p (and
note that end-to-end glass-to-glass latency on this product is dominated by SRT
latency, not by encode), the correct outcome is to close the question, not to ship the
patch.

### c.5 — Mandatory hardware validation (non-negotiable gate)

`auto_tile` changes the **bitstream**, not merely the scheduling: a tiled HEVC stream
carries `tiles_enabled_flag` and tile-column syntax in its PPS (a.6) and partitions
every frame. Our output is not consumed by us — it is consumed by the whole downstream
chain. Nothing may ship without all of the following, on real hardware:

1. **Tiled-bitstream conformance across downstream decoders.** The stream must decode
   correctly, with no tile-boundary artefacts, on every consumer in the path: the cloud
   edge (`irl-srt-server` / SLS re-serve), the platform's browser players, and the
   third-party ingests operators actually stream to. This risk is not hypothetical —
   mpp#790 exists *because* a user found RK3588's tiled 4K HEVC software-decoding at
   half speed with under half the CPU utilisation on a PC. A tiled stream is a
   **field-visible** change, and it degrades at tile seams rather than failing cleanly.
2. **Same-codec passthrough interaction.** cerastream can pass a compressed capture
   through without re-encoding; confirm the change is inert on that path.
3. **Rate control under tiling.** Verify the adaptive bonded-bitrate loop still tracks
   its target — tiling redistributes bits within a frame, and the 20 ms bitrate loop
   writes `bps` on the same element.
4. **Latency measured both ways**, since latency is the entire claimed benefit (c.4).
5. **On the RK3588 board, on the vendor 6.1 kernel the image actually ships**, with the
   real MPP/plugin/kernel combination — not a dev host, not emulation. Per
   [`hardware-validation.md`](hardware-validation.md) policy, a gated claim is never
   promoted to a validated one.

### c.6 — Cost / risk register

| Item | Cost / risk |
|---|---|
| Plugin patch | small (one enum entry, one property, one config call, no new dependency) |
| Patch targeting | must be written against the **shipped** build's vintage, not current upstream (b.7) |
| Packaging | **the real cost** — Route C's element-name/registry collision with the apt-installed radxa package (c.3) |
| Ongoing maintenance | we own ABI + security updates for a vendored plugin, indefinitely, per the `fallbackswitch` precedent |
| Codec scope | **HEVC only** — an H.264 program stream gets nothing |
| Downstream compatibility | tiled bitstream must be proven against every consumer (c.5.1) |
| Expected benefit | **UNCONFIRMED**, latency-only by the vendor's own account, at the resolution least likely to show it |

---

## (d) Decision: no plugin change in this plan

**Per the user's decision of 2026-08-07, this plan makes NO GStreamer plugin change.**
`auto_tile` is settled here as a *written verdict only*. Concretely, and this is the
boundary:

- **No** fork, patch, rebuild, or repackage of `gstreamer1.0-rockchip1`.
- **No** change to `image-building-pipeline` — no manifest edit, no package change, no
  pin bump. The manifest was read, read-only, to obtain the URL and SHA-256 used in (b).
- **No** `versions.yaml` change.
- **No** kernel patch and no change to either `rk3588-*-patches` repo. Kernel-side
  dual-core qualification is owned elsewhere (the sibling `image-pipeline-quality`
  effort), not here.
- The `auto_tile` investigation changed neither cerastream code nor the
  GStreamer plugin. See the [dual-core verdict row](../agents/where-to-look.md#where-to-look).

What this plan *does* deliver is the finding itself, so the question is never re-opened
from zero:

1. **Multi-session dual-core balancing already works, with no action at all** (a.2).
2. **`auto_tile` is a latency lever, not a throughput lever** — the vendor says total
   speed is unchanged without it (a.5).
3. **The shipped plugin cannot express `auto_tile`** — evidence-backed, artefact-level,
   reproducible (b.8).
4. **The one lever that would change single-session behaviour is a plugin patch** whose
   benefit at our resolution is UNCONFIRMED, whose packaging route has an unresolved
   registry collision, and whose bitstream change must clear downstream-decoder
   conformance (c.3–c.5).

If a future effort revisits this, start at (c) — and start by **measuring** (c.4), not
by patching.

---

## Amendment (2026-08-31): Route B is accepted, for reasons other than `auto_tile`

Everything above this line stands as written and is deliberately unmodified. One thing
it says has since changed: **Route B in c.3 — fork, rebuild `gstreamer1.0-rockchip1`,
republish, repin the manifest — has been ACCEPTED**, by the `gstreamer-rockchip-fork`
effort. The resulting repository is
[CERALIVE/gstreamer-rockchip](https://github.com/CERALIVE/gstreamer-rockchip); the package
it produces, `gstreamer1.0-rockchip-ceralive`, is the drop-in replacement for the radxa
build this note's §c.3 treated as immovable.

Read that as a change of premises, not a change of verdict. Nothing here re-opens
`auto_tile`: it is still a latency lever at a resolution unlikely to show one (a.5,
c.4), the measurement demanded in c.4 has still not been taken, and the c.5 conformance
gate is still owed by anyone who wants the property. What moved is the **cost** side of
c.6. Route B was rejected as "highest blast radius" because it meant taking on an
ABI-match burden and a republish pipeline for the sake of one property. That burden was
taken on anyway, for three reasons that have nothing to do with tiling:

- **First-party control over the RK3588 MPP plugin.** The board's encode and decode path
  ran on a third-party binary we could neither patch nor time. Every defect found in it —
  the RK3588 preview-tee allocator loss among them, which this note's own c.3 had no route
  to fix — was blocked on somebody else's release cadence.
- **A verified fix ledger, not a patch pile.** The fork carries 23 first-party bug fixes
  plus verified upstream cherry-picks, each one independently reviewed and recorded in
  the repository's `docs/fix-audit.md`. That ledger is what makes the ongoing ABI and
  security ownership c.6 warns about tractable rather than open-ended.
- **GStreamer 1.26 / Debian trixie.** The device moved to trixie, and radxa's
  `gstreamer1.0-rockchip1` 1.14-4 predates trixie support entirely — it is a bookworm
  pool build against GStreamer 1.22. The fork builds and tests against both 1.22 and
  1.26. This alone would have forced the question; `auto_tile` did not.

**The rollback lever c.3 asked for exists, and it is one line.** The device image is
designed to consume the fork through a URL + SHA-256 swap of the existing
`gstreamer1.0-rockchip1` row in `image-building-pipeline`'s
`manifests/rk3588-userspace-deb-versions.txt`, with the original radxa row preserved
directly above it, commented out. Same row, same platform layer, same fetch mechanism —
reverting is uncommenting one line. That also answers the "hardest unresolved question"
c.3 left open: there is no registry collision to settle, because this is a package
*replacement* in the platform layer rather than a second `.so` shadowing an
apt-installed one, and it is the reason Route B became cheaper than the Route C this
note preferred.

**Not yet true, as of this note's date:** that pin swap has not landed. The manifest
still names radxa 1.14-4, and no device image has been built or flashed carrying the
first-party package. Route B is accepted and the fork exists; the image consuming it is
pending. Do not read this amendment as shipped reality — check the manifest.

One concrete thing gates that swap, and it is worth knowing before anyone flips the row
early. The fork's encoder element spells its runtime bitrate property `bitrate`, with
`bitrate-min`/`bitrate-max`; this repo's RK3588 HAL profile still binds the OLD radxa
spelling `bps` (`profiles/mod.rs`, `gobject_property`). GLib does not error on a write to
a property an element does not have — it warns and no-ops — so pinning the fork ahead of
that rename would leave the 20 ms bitrate loop silently writing into nothing, and the
adaptive bonded bitrate would stop adapting with no failure anywhere to see it. The rename
ships from this repo, in its own release, before the pin moves.

---

## Cross-references

Current builder shapes are generated in [PIPELINES.md](../PIPELINES.md).
The island builder simplification does not change this note's `auto_tile` verdict.

| Topic | Where |
|---|---|
| RK3588 encoder selection + the `static_properties` seam a patch would touch | `crates/cerastream-hal/src/profiles/rk3588.rs` |
| Vendored-plugin packaging precedent (build from source, ship the `.so` in our `.deb`) | [`gst-plugins-packaging.md`](gst-plugins-packaging.md) |
| Board bottleneck profile — the encoder is not the hot spot | [`perf-register.md`](perf-register.md) |
| Hardware-gated validation policy (never promote a gated claim) | [`hardware-validation.md`](hardware-validation.md) |
| The pinned `gstreamer1.0-rockchip1` artefact (read-only) | `image-building-pipeline/v2/manifests/rk3588-userspace-deb-versions.txt` |
| The accepted Route-B fork and its fix ledger (2026-08-31 amendment) | [CERALIVE/gstreamer-rockchip](https://github.com/CERALIVE/gstreamer-rockchip) |
