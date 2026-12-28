# Per-platform hardware validation

Validation matrix for the four HAL platforms (`crates/cerastream-hal/src/profiles.rs`)
plus the aarch64 cross-compile gate. Two layers:

1. **Cross-compile + emulated boot** — the workspace builds for
   `aarch64-unknown-linux-gnu` and the artifact boots under QEMU. Reproducible in
   CI; see [`../../ci/cross/README.md`](../../ci/cross/README.md). **Emulation is
   boot-only** — it never stands in for hardware-encode validation.
2. **Hardware encoder validation** — on each board, verify the HAL's encoder
   element + static-property mapping is real (`gst-inspect`) and a real encode
   runs (`gst-launch`). Driven by [`../../tests/hw-smoke.sh`](../../tests/hw-smoke.sh)
   and the availability gate
   [`../../crates/cerastream-transport/tests/check-gst-plugins.sh`](../../crates/cerastream-transport/tests/check-gst-plugins.sh).

The Rust HAL is the source of truth; `tests/hw-smoke.sh`'s per-platform table
mirrors it (a drift makes Phase A fail).

> **Honesty rule (matches the kiosk hardware-gate convention):** no HAL claim is
> "validated" until its REQUIRED items are checked on the real board with evidence
> captured. No QEMU result is presented as hardware validation. A platform with no
> board in hand is an explicit hardware-gated checklist, not a silent pass.

---

## 1. Results matrix

Dev-environment run (x86_64 host, GStreamer 1.28.3; no RK3588/Intel-media
stack). The run's evidence is captured in the orchestration evidence store outside
this repo; the commands in §2–§3 regenerate it standalone.

| Platform | Target / encoder | aarch64 cross | Emulated boot | HW property mapping | HW real encode | Status |
|----------|------------------|---------------|---------------|---------------------|----------------|--------|
| `generic` | x86/arm64 · `x264enc` (H.264) | ✅ builds | ✅ qemu `--version` | ✅ props verified | ✅ 503 KB H.264 TS | **VALIDATED** (x86) |
| `jetson` | aarch64 · `nvv4l2h265enc`/`nvv4l2h264enc` | retained historical profile | n/a | n/a | n/a | **DEFERRED — not currently planned** |
| `rk3588` | aarch64 · `mpph265enc`/`mpph264enc` | ✅ builds | ✅ qemu `--version` | ✅ props verified | ✅ H.264 + H.265 TS | **VALIDATED** — historically on the Rock 5B+ vendor 6.1 kernel (§3.6); re-validated on the mainline/edge **island** kernel with real 4K59.94 HDMI-RX capture for both codecs on the Orange Pi 5+ (§3.7) |
| `n100` | x86_64 · `qsvh265enc`/`qsvh264enc` (VA-API) | n/a (x86) | n/a | ⛔ board-gated | ⛔ board-gated | **HW-GATED** |

`tests/hw-smoke.sh all` → `MATRIX SUMMARY: passed=2 gated=2 failed=0`.

> "aarch64 cross / emulated boot" is one workspace-wide artifact (the
> `cerastream` ELF), shared by the three arm64 platforms; `n100` is x86_64 so it
> uses the native build, not the cross artifact.

### Availability gate (feeds Task 37 `.deb` Depends)

`check-gst-plugins.sh` on the dev host: all REQUIRED present (RTMP-egress chain +
`fallbackswitch`); report-only gaps are exactly the per-board encoder rows
(`nvv4l2h264enc`, `vaapih264enc`, …) validated on hardware below, plus the AAC
encoders and `srtsrc`. The per-board `Depends` derivation is Task 37; the
`fallbackswitch` packaging decision is
[`gst-plugins-packaging.md`](gst-plugins-packaging.md).

---

## 2. aarch64 cross-compile gate (reproducible, CI)

```bash
docker build -t cerastream-cross-aarch64 -f ci/cross/Dockerfile.aarch64 ci/cross
docker run --rm -v "$PWD":/src -w /src cerastream-cross-aarch64 ci/cross/build-cross.sh
file target/aarch64-unknown-linux-gnu/release/cerastream   # -> ELF 64-bit … ARM aarch64
# emulated boot smoke (NOT hardware):
docker run --rm -v "$PWD":/src -w /src cerastream-cross-aarch64 \
  qemu-aarch64-static target/aarch64-unknown-linux-gnu/release/cerastream --version
```

Sysroot: `debian:bookworm-slim` (== device rootfs) + `gcc-aarch64-linux-gnu` +
`libgstreamer1.0-dev:arm64` + `libgstreamer-plugins-base1.0-dev:arm64` +
`libsrt-openssl-dev:arm64`. Resolved arm64 ABI: srt 1.5.1, GStreamer 1.22.0.

---

## 3. Hardware-gated checklists (run on the real board)

For each platform: bring the board up, then run `tests/hw-smoke.sh <platform>` —
it auto-detects the encoder element and runs Phase A + Phase B, or prints the exact
commands and exits 77 if the element is missing. Sign-off flips the matrix row to
VALIDATED and captures evidence into `test-results/` (repo-local).

Pre-flight (all boards):
- [ ] Board boots a CeraLive aarch64 image; `cerastream --version` runs natively.
- [ ] `crates/cerastream-transport/tests/check-gst-plugins.sh` → required all OK
      (`fallbackswitch` present — shipped in the cerastream `.deb`, see
      `gst-plugins-packaging.md`).
- [ ] The platform's encoder element is installed (matrix `Depends`, Task 37).

### 3.1 Jetson (`nvv4l2*`, NVMM, bits/second) — DEFERRED — not currently planned

This checklist is retained only as dormant engineering context. It is not a
production-launch gate unless Jetson is explicitly re-opened.

HAL claims (`profiles.rs::Jetson`): H.265 `nvv4l2h265enc` {control-rate, qp-range,
iframeinterval, preset-level, maxperf-enable, EnableTwopassCBR, insert-sps-pps};
H.264 `nvv4l2h264enc` {control-rate, maxperf-enable, insert-sps-pps}; convert
`nvvidconv`; caps `video/x-raw(memory:NVMM)`; bitrate `bitrate` in **bps**.

- [ ] **Property mapping:** `gst-inspect-1.0 nvv4l2h265enc` and
      `gst-inspect-1.0 nvv4l2h264enc` expose every claimed property + `bitrate`.
      (`tests/hw-smoke.sh jetson` Phase A asserts this and fails closed on drift.)
- [ ] **bps confirmation:** `bitrate` is bits/second (NOT kbps) — the L4T
      `nvv4l2h26xenc` convention the HAL `VENC_BPS` encodes; a 4 Mbps target is
      `bitrate=4000000`.
- [ ] **Real encode (H.265 default):**
      ```
      gst-launch-1.0 -e videotestsrc num-buffers=30 ! videoconvert ! videoscale ! \
        video/x-raw,width=640,height=480,framerate=30/1 ! nvvidconv ! \
        'video/x-raw(memory:NVMM)' ! nvv4l2h265enc control-rate=1 iframeinterval=60 \
        preset-level=4 maxperf-enable=true insert-sps-pps=true bitrate=4000000 ! \
        h265parse ! mpegtsmux ! filesink location=test-results/hw-smoke/jetson-h265.ts
      ffprobe -hide_banner test-results/hw-smoke/jetson-h265.ts   # -> hevc, non-empty
      ```
- [ ] **H.264 path:** rerun `tests/hw-smoke.sh jetson --codec h264`.
- [ ] **Live capture (real source, not videotestsrc):** swap the leg for the HDMI
      capture source and confirm a clean 60 s encode (the engine's real-source seam).

### 3.2 RK3588 (`mpp*`, NV12, in-encoder scale, bits/second) — REQUIRED

HAL claims (`profiles.rs::Rk3588`): H.265 `mpph265enc` {zero-copy-pkt, qp-max, gop,
width, height}; H.264 `mpph264enc` {zero-copy-pkt, qp-max, gop}; convert none
(scales inside the encoder); caps `video/x-raw,format=NV12`; bitrate **bps**.

- [x] **Property mapping:** the first-party `mpph265enc` / `mpph264enc` expose
      every claimed property plus `bitrate`, `bitrate-min`, and `bitrate-max` in
      bits/second. The HAL `MPP_BPS.gobject_property` and `tests/hw-smoke.sh`
      Phase A mirror `bitrate`.
- [ ] **In-encoder scale:** the `width`/`height` props are accepted on
      `mpph265enc` (the HAL relies on the encoder scaling, with an empty convert
      chain) — confirm output resolution matches `width=1920 height=1080`.
- [x] **Real encode (H.265 default):**
      ```
      gst-launch-1.0 -e videotestsrc num-buffers=30 ! videoconvert ! videoscale ! \
        video/x-raw,width=640,height=480,framerate=30/1 ! videoconvert ! \
        video/x-raw,format=NV12 ! mpph265enc zero-copy-pkt=0 qp-max=51 gop=120 \
        width=1920 height=1080 bitrate=4000000 ! h265parse ! mpegtsmux ! \
        filesink location=test-results/hw-smoke/rk3588-h265.ts
      ffprobe -hide_banner test-results/hw-smoke/rk3588-h265.ts   # -> hevc, non-empty
      ```
- [x] **H.264 path:** `tests/hw-smoke.sh rk3588 --codec h264`.
- [x] **Live capture:** real HDMI source, clean 60 s encode — satisfied for **H.264**
      at one specific mode (4K59.94, mainline/edge kernel, both boards); see §3.6 for
      the exact evidence and its scope.

**Evidence (2026-07-16):** On the Rock 5B+ at `192.168.78.131`, the updated
`tests/hw-smoke.sh rk3588` passed both synthetic `videotestsrc` codecs with the exact
results `STATUS: PASS (HAL props verified + real encode produced 304936-byte TS)` for
H.264 (`EOS clean, 304936 bytes, ffprobe video codec='h264'`) and `STATUS: PASS (HAL
props verified + real encode produced 453456-byte TS)` for H.265 (`EOS clean, 453456
bytes, ffprobe video codec='hevc'`). This used the RK3588 MPP userspace
packaging fix (tsukumijima MPP plus radxa `gst-rockchip1.14-4`), which registers the
`mpph264enc`/`mpph265enc` elements and produces the ffprobe-confirmed output. Live HDMI
capture and a 60 s soak were not run.

**Re-validation (2026-07-20):** Re-ran on the same Rock 5B+ (`radxa,rock-5b-plus` /
`rockchip,rk3588` in `/proc/device-tree/compatible`) against the shipped
`cerastream 2026.7.2` binary at `/usr/bin/cerastream`. `tests/hw-smoke.sh rk3588
--codec h264` selected encoder `mpph264enc` and returned `STATUS: PASS (HAL props
verified + real encode produced 304936-byte TS)` (`EOS clean, 304936 bytes, ffprobe
video codec='h264'`), exit 0; `tests/hw-smoke.sh rk3588 --codec h265` selected
`mpph265enc` and returned `STATUS: PASS (HAL props verified + real encode produced
453456-byte TS)` (`EOS clean, 453456 bytes, ffprobe video codec='hevc'`), exit 0.
Both Phase-A property maps — including the then-shipped RK3588 `bps` dynamic bitrate knob — verified
against the HAL with zero drift; the byte sizes reproduce the 2026-07-16 run exactly.
The systemd boot-parity gate also ran **GREEN (6/6)** on this board with
`BOOT_PARITY_PROFILE=rk3588` — see
[`boot-parity-results.md`](boot-parity-results.md) §"RK3588 profile — live board run
(2026-07-20)". Live HDMI capture + 60 s soak remain unrun (§3.2 "Live capture",
tracked in device-stability-wrapup Todo 8).

**RØDE MJPEG capture → HW decode → HW encode (2026-07-20):** On the same Rock 5B+, the
real UVC capture path was validated end-to-end for BOTH output codecs. The RØDE "HDMI to
USB-C" dongle enumerates at `/dev/video1`, classified by the engine as `kind:"mjpeg"`
with `image/jpeg` caps (1920×1080 @ 60/50/30/20/10 fps, plus 1600×1200…640×480) —
confirmed over the control socket (`hello` → `list-devices`, engine 2026.7.2, schema
0.4.0). The exact `builder.rs::rk_usb_mjpeg` graph
(`v4l2src ! image/jpeg,1920x1080 ! mppjpegdec ! mpph26xenc ! h26xparse ! mp4mux`) was
run standalone with `gst-launch-1.0 -e -v` and `GST_DEBUG=mppjpegdec:5`:

- **H.265:** realized pipeline dump shows `GstMppJpegDec:mppjpegdec0` src caps
  `video/x-raw, format=NV12, 1920×1080` → `GstMppH265Enc:mpph265enc0`; clean EOS, exit 0.
  `ffprobe` → `codec_name=hevc`, 1920×1080, **300 frames**, duration 9.998 s.
- **H.264:** same graph with `mpph264enc`; realized dump shows `GstMppJpegDec:mppjpegdec0`
  → `GstMppH264Enc:mpph264enc0` (profile High); clean EOS, exit 0. `ffprobe` →
  `codec_name=h264`, 1920×1080, **300 frames**, duration 9.998 s.

**HARD PASS on the hardware decoder:** `mppjpegdec` (Rockchip MPP, Rank primary+1/257) is
the decoder in every realized pipeline — the software `jpegdec` (Rank primary/256) never
appears. Because the pipeline names `mppjpegdec` explicitly (no `decodebin` autoplug),
there is zero possibility of a silent software fallback; the MPP debug proof
(`gst_mpp_jpeg_dec_start:<mppjpegdec0> started`, `MPP is not able to generate pts`, `RGA
enabled`) confirms the hardware path executed.

**Why the RØDE is MJPEG-only (not a probe gap):** the dongle advertises no
hardware H.264/H.265 over UVC — proven at the raw USB-descriptor level (UVC 1.0,
YUY2 + MJPEG formats only, no Frame-Based H.264 GUID, no Extension Unit). The
general UVC-H.264 detection decision tree and this device's full descriptor
case study are the durable record, so the "does the RØDE really do H.264?"
question is never re-litigated:
[gstlibuvch264src `docs/notes/uvc-h264-detection.md`](https://github.com/CERALIVE/gstlibuvch264src/blob/main/docs/notes/uvc-h264-detection.md).
The `kind:"mjpeg"` classification above is therefore correct — the engine
encodes from the device's MJPEG output because that is what the hardware offers.

**RØDE UVC re-open flakiness (finding):** the dongle wedges after a pipeline teardown —
a subsequent `mppjpegdec` run fails at the first frame with `mppdec: failed to get
packet` → `v4l2src: Internal data stream error (-5, EIO)`. This is a device-side UVC
re-open issue (NOT a software `jpegdec` fallback, NOT an MPP defect); a USB unbind/bind
restores it, after which the first capture succeeds. Back-to-back standalone captures on
this dongle therefore need a device reset between runs.

**Live product-path egress (dashboard-driven) — DEFERRED, root-caused:** the real
CeraUI-dashboard flow (select RØDE MJPEG source → server → H.264/H.265 → Start) was
driven via Playwright and cerastream received the start and began constructing the same
`rk_usb_mjpeg` (mpp/RGA) graph, but a full frames-flowing egress was blocked by a stack
of board-environment gaps unrelated to the capture→encode path, each root-caused:
(1) the board's GStreamer lacks `gstreamer1.0-alsa`/`alsasrc`, which the `usb_mjpeg`
pipeline's `rk_audio` leg (`hw:CARD=usbaudio`) requires unconditionally — installing it
unblocked the audio leg; (2) the device has no configured SRTLA bonding uplink and the
`srtla_send` → `srtla_rec` registration is rejected with `Connection registration
failed: No group found` (a bonding-protocol concern); (3) with audio-switching enabled
(post-`alsasrc`) cerastream builds a multi-leg capture graph that fails `v4l2src …
not-negotiated (-4)` on the signal-less HDMI leg. The mppjpegdec HW-decode proof above
(standalone, both codecs) is the authoritative capture→HW-encode validation; the live
egress + a 60 s soak remain to be re-run once the `gstreamer1.0-alsa` image gap and the
local SRTLA receiver are in place.

**Preview tee vs. the MPP encoder buffer pool — RGA stride-pad failure (2026-07-27, FIXED):**
On the same Rock 5B+ (8 GiB), any stream with the preview leg spliced flooded
`journalctl -u cerastream.service` with `RgaBlit(1513) RGA_BLIT fail: Invalid argument`
from the first frame onward, paired 1:1 with kernel `rga: RGA_MMU unsupported memory
larger than 4G!` + `scheduler core[4] unsupported mm_flag[0x8]!`. Measured **13 497
`RGA_BLIT fail` lines and 54 003 total journal lines in a 136 s run**.

Chain, established by live A/B on the board (`GST_DEBUG=mppenc:5`, which reports
`using imported buffer` / `using RGA converted buffer` / `using software converted
buffer` per frame):

1. `mpph26xenc` proposes a DRM/dmabuf pool upstream, with a `GstVideoAlignment`
   padding 1080 rows to MPP's 16-row-aligned 1088. It can only take input
   zero-copy from that pool: `gst_mpp_allocator_import_gst_memory()` returns NULL
   for anything that is not dmabuf memory.
2. `GstTee` never forwards a downstream pool. Its allocation-query handler
   aggregates every src pad, keeps only size/min-buffers, and re-adds a **NULL**
   pool (`gsttee.c`, "ignore the allocators … tied to downstream allocation").
   This happens even with a single src pad — verified.
3. So the preview tap in front of the program encoder makes upstream deliver plain
   system memory, the encoder falls into `gst_mpp_enc_convert()`, and librga is
   asked for a per-frame `1920x1080 -> 1920x1088` stride-pad blit
   (`rect[0,0,1920,1080,1920,1080,2816,0]` → `rect[…,1088,2816,0]`, format 2816 =
   `RK_FORMAT_YCbCr_420_P`/I420 — the switch-normalized leg format).
4. The blit is submitted with a bare **user virtual address** (`vir` set, `fd` 0),
   so only RGA2 can serve it — and RGA2 drives a 32-bit MMU. On a board with RAM
   above the 4 GiB line the pages are unmappable and every blit fails forever; the
   encoder then does a full **software** frame copy per frame.

`fallbackswitch` was cleared as a cause (it proxies the query correctly), as were
`videoconvert`/`videoscale`/`videocrop`/`videobalance` inserted after the tee — all
stay in passthrough and allocate nothing. **This is source-independent**: it was
reproduced with the test-pattern source and with a decoder-fed leg at its real
runtime shape, because every capture leg is switch-normalized to system-memory
I420 before the encoder regardless of source.

Fixed by `preview::mpp_tap::splice_program_tap`: for an MPP program encoder the
splice re-points `tee -> encoder` through `videoconvert ! video/x-raw,format=NV12`.
The format change is load-bearing — with real work to do `videoconvert` leaves
passthrough and allocates its output from the encoder's own MPP pool, restoring the
zero-copy import. `NV12` is also the HAL's RK3588 `source_caps_preference` and MPP's
native encode format.

**Verification (same board, real `cerastream.service`, test-pattern source at
1920x1080/60, H.265, 135 s each):**

| | `RGA_BLIT fail` | `rga_api version` init | journal lines |
|---|---|---|---|
| before (`2026.7.2`) | 13 497 | 1 | 54 003 |
| after (this fix) | **0** | **0** | **10** |

`rga_api version` prints exactly once per process on librga's first use, so a zero
count proves librga was never entered at all — not merely that the blit stopped
failing. Frames flowed in both runs (SRT receiver accepted the connection; encoder
configured `h265e_proc_prep_cfg w:h [1920:1080] stride [1920:1088]` in both).

### 3.3 N100 / Intel (`qsv*` or VA-API, NV12, kilobits/second) — REQUIRED

HAL claims (`profiles.rs::N100`): H.265 `qsvh265enc` {gop-size, rate-control,
target-usage, low-latency}; H.264 `qsvh264enc` {rate-control, target-usage,
low-latency}; convert `videoconvert`; caps `video/x-raw,format=NV12`; bitrate
**kbps**.

- [ ] **Element family:** confirm which Intel stack the board ships — `qsvh26xenc`
      (gstreamer1.0-qsv / oneVPL) **or** VA-API `vah26xenc`. The HAL targets `qsv*`
      per the fixtures; if the board only has VA-API, record the mapping
      (`vah265enc` props differ — `rate-control`, `target-usage` map; capture the
      exact `gst-inspect` and reconcile with `profiles.rs` before promoting).
- [ ] **Property mapping:** `gst-inspect-1.0 qsvh265enc` / `qsvh264enc` expose every
      claimed property + `bitrate` (`tests/hw-smoke.sh n100` Phase A).
- [ ] **kbps confirmation:** `bitrate` is kilobits/second (HAL `VENC_KBPS`); a
      4 Mbps target is `bitrate=4000`.
- [ ] **Real encode (H.265 default):**
      ```
      gst-launch-1.0 -e videotestsrc num-buffers=30 ! videoconvert ! videoscale ! \
        video/x-raw,width=640,height=480,framerate=30/1 ! videoconvert ! \
        video/x-raw,format=NV12 ! qsvh265enc gop-size=60 rate-control=1 \
        target-usage=7 low-latency=true bitrate=4000 ! h265parse ! mpegtsmux ! \
        filesink location=test-results/hw-smoke/n100-h265.ts
      ffprobe -hide_banner test-results/hw-smoke/n100-h265.ts   # -> hevc, non-empty
      ```
- [ ] **H.264 path:** `tests/hw-smoke.sh n100 --codec h264`.

### 3.4 UVC H.265 capture path (RK3588 now; x86/N100 when in hand; Jetson DEFERRED — not currently planned) — REQUIRED-BUT-UNRUN

The `UvcH265` source (`InputKind::UvcH265` / `SourceKind::UvcH265`) reuses the
dual-codec `libuvch264src` element negotiated to `video/x-h265`, parses the
camera's elementary stream with `h265parse`, decodes it, and re-encodes with the
platform's existing H.265 encoder (§3.1–§3.3). It is a source variant, not a new
encoder, so it shares each board's encoder validation above and adds an input
decode step.

**Status:** The `UvcH265` variant is implemented in `crates/cerastream-core/src/sources/spec.rs`
and routes through the dual-codec `libuvch264src` element (negotiated to `video/x-h265`).
The `media_type` field is surfaced in `list-devices` responses (Task 6, T21 in
`openspec/changes/cerastream-capabilities/tasks.md`). Graph realization tests pass
on generic (x86) with synthetic caps; hardware validation is **required-but-unrun**
pending a UVC H.265 camera on each board.

| Board | input decode | re-encode |
|-------|--------------|-----------|
| Jetson | `nvv4l2decoder` (codec from caps) | DEFERRED — not currently planned |
| N100 | `qsvh265dec` | `qsvh265enc` (§3.3) |
| RK3588 | `mppvideodec` (codec from caps) | `mpph265enc` (§3.2) |

- [ ] **Camera exposes an H.265 pad:** the UVC device advertises a `video/x-h265`
      format (`libuvch264src`'s dual H.264/H.265 pad template).
- [ ] **Input decode:** the per-board decoder ingests the camera's H.265 —
      `qsvh265dec` must be installed on N100; the RK decoder detects the
      codec from caps.
- [ ] **Real encode:** with a UVC H.265 camera attached, run the board's
      `uvc_h265` graph end-to-end and confirm an `hevc`, non-empty MPEG-TS.
- [ ] **Gating:** `uvc_h265_realizes_on_hardware`
      (`crates/cerastream-core/src/graph/builder.rs`) is `#[ignore]`d — CI never
      runs it (no UVC H.265 camera / platform encoder present). Un-ignore it only
      on a board with the camera attached; no QEMU pass counts (honesty rule).

---

### 3.5 RK3588 H.265 encoder preflight — RUN, PASS (see §3.6 for the board evidence)

Reproduced on a Rock 5B+ (`2026.7.3+dcfc887`, 2026-08-14): a `start` for
**4K59.94 H.265 — the RK3588 platform DEFAULT codec** — is rejected by the driver
(`mpp_service_cmd_send ioctl MPP_IOC_CFG_V1 failed ret -1 errno 22`,
`hal_h265e_v580_start send cmd failed 22` ×4), after which librockchip-mpp walks
an out-of-range buffer index (`hal_bufs_get_buf invalid input … buf_idx 4`) and
the process dies with `status=11/SEGV`. The RPC never answers; systemd restarts
the unit.

The engine now runs an out-of-process preflight before building a transcode
session ([hardware encoder preflight](../agents/hardware-encoder-preflight-an-encoder-that-segfaults-must-no.md#hardware-encoder-preflight-an-encoder-that-segfaults-must-not-take-the-engine-2026-08-14-exists)), so the crash becomes
`EngineError::ParamsInvalid` naming the codec and geometry. This conversion is
now proven against the real SIGSEGV on real boards — see §3.6.

On the board, verify:

```bash
# 1. the child alone: refuses/crashes for H.265 4K59.94, survives for H.264
cerastream probe-encoder --platform rk3588 --codec h265 --resolution 3840x2160 --framerate 59.94; echo "exit=$?"
cerastream probe-encoder --platform rk3588 --codec h264 --resolution 3840x2160 --framerate 59.94; echo "exit=$?"

# 2. the engine: a 4K59.94 H.265 `start` answers a TYPED error and the unit stays up
systemctl show -p NRestarts --value cerastream.service   # must not increment
```

PASS = the H.265 `start` returns `cerastream.params.invalid` naming H265 and
`3840x2160`, `NRestarts` is unchanged across the attempt, and an H.264 `start`
on the same board still succeeds. Fixing the underlying VEPU580 rejection is
MPP/kernel work outside this repo.

### 3.6 4K59.94 HDMI-RX hardware-validation campaign (2026-08-14)

This campaign ran the §3.2 "Live capture" checklist item and the §3.5 runbook for
real, on real hardware, against a real HDMI-RX signal, on **both** RK3588 boards in
hand — a Rock 5B+ and an Orange Pi 5 Plus, both on the mainline/edge `7.1.7-ceralive-rk3588`
kernel track.

**2026-08-31 kernel-7.2 converter-selection recheck — capture selection fixed,
end-to-end start blocked by a separate plugin-property mismatch.** Kernel 7.2
exposes RGA3 before RGA2, moving generic `v4l2convert` onto RGA3. The engine now
enumerates converter factories once and resolves the endpoint whose authoritative
`VIDIOC_QUERYCAP` identity is driver `rockchip-rga`, card `rga2`; it never assumes
the board's current `v4l2video1convert` name. On the Rock 5B+, `/dev/video0` reported
card `rga3`, `/dev/video1` card `rga2`, and the test engine passed this selection
gate. The attached FX30 signal was 3840×2160 progressive 59.94 and HDMI-RX exposed
one-plane NV16 (4:2:2). The start could not reach PLAYING because the installed
`mpph264enc` exposes `bitrate` while this branch's HAL writes `bps`, causing
`property 'bps' of type 'GstMppH264Enc' not found`. That encoder-package contract
drift is independent of converter selection and was not changed in this capture-only
fix. Therefore this recheck does not add a new end-to-end H.264 pass.

**2026-09-01 bitrate correction board recheck — PASS.** The RK3588 HAL program
and hardware-preview descriptors now target the first-party plugin's `bitrate`
property while retaining `BitrateUnit::BitsPerSecond`, the `venc_bps` lookup
handle, and raw bits/second writes. The focused HAL and engine regression tests
pass. A cross-built engine was deployed to the Rock 5B+ against
`gstreamer1.0-rockchip-ceralive 1.14.4+ceralive.1`; `gst-inspect-1.0 mpph264enc`
reported `bitrate`/`bitrate-min`/`bitrate-max` as BPS properties. With the FX30
still listed as 3840×2160 progressive 60000/1001 on `/dev/video2`, the engine
selected RGA2 (`v4l2video1convert`, `advertises_nv16m=false`) and the direct H.264
start returned `{"session_id":"cs-1","state":"streaming"}`. The subsequent
`stop` returned `idle`, and `cerastream.service` remained active.

**Forward-compatible policy recheck (2026-09-01) — PASS.** The same probe now also
enumerates `VIDEO_OUTPUT_MPLANE` formats. On the unchanged v7.2 board, RGA3
(`/dev/video0`) advertised `NM16` (`V4L2_PIX_FMT_NV16M`) while RGA2 (`/dev/video1`)
did not. The cross-built engine's own decision line was
`factory=v4l2video1convert node=/dev/video1 driver=rockchip-rga card=rga2
advertises_nv16m=false`, proving the capability gate still declines RGA3 today.
Pure fixtures prove the same policy flips to RGA3 when NM16 is absent and retains
RGA2 when no RGA3 endpoint exists. The bitrate-property correction above removes
the former plugin mismatch and completes the end-to-end H.264 start.

**H.264 — real capture, satisfies §3.2 "Live capture" for this codec.** With the FX3
HDMI-to-USB-C dongle feeding a genuine 3840×2160@59.94 (60000/1001) signal, cerastream
captured through the RK3588 HAL's HDMI capture-normalization path (RGA/`v4l2convert`)
and encoded H.264 for 68 s on the Rock and 62.6 s on the Orange Pi — both well past the
60 s bar. `ffprobe` confirmed the received MPEG-TS at the requested resolution and
`60000/1001` framerate on both boards, with a clean decode. Frame-timing precision was
measured to the millisecond: on the Rock, all **4079 of 4079** inter-frame gaps landed
within 0.006 ms of the 16.6833 ms nominal 59.94 period (three distinct PTS-grid values,
zero gaps over 25 ms); on the Orange Pi the same measurement was clean for the first
60.71 s of the run (one outlier at the very end, inside teardown, not inside the
measured window). Zero decode errors on the Orange Pi's full 62.6 s file; the Rock's one
decode error was the truncated trailing frame at teardown, outside the 60 s bar.

**H.265 — the encoder itself now produces genuine decodable HEVC at the same
geometry, after two fixes, but this is NOT an end-to-end real-camera pass.** At
the same 4K59.94 geometry, the RK3588 H.265 encoder now produces genuine decodable
HEVC — but only after two separate fixes landed during this campaign, in two
different repos, and the two fixes were validated at two different levels that must
not be conflated:

- **(a) `cerastream` PR #116 (merged).** Before this fix, an H.265 `start` at 4K59.94
  crashed the whole `cerastream.service` with `status=11/SEGV` — the VEPU580 HAL
  rejected the configuration and librockchip-mpp then walked an out-of-range buffer
  index instead of surfacing the rejection. PR #116 added the §3.5 out-of-process
  preflight, converting that crash into a typed, recoverable `EngineError::ParamsInvalid`
  (`cerastream.params.invalid` naming the codec and geometry). This is a **crash-survival**
  fix, not a fix to the underlying rejection: on both boards, before the kernel fix below
  landed, an H.265 `start` at 4K59.94 answered the typed error in ~105–112 ms, `NRestarts`
  stayed `0`, and an H.264 `start` on the same running instance kept working. That
  behavior is confirmed on both the Rock and the Orange Pi.
- **(b) `rk3588-kernel-patches` PR #9 (merged) — a DIFFERENT, sibling repo, NOT
  cerastream, and validated at the ENCODER level only, on the Rock ONLY, with a
  SYNTHETIC source.** The actual root cause of the VEPU580 H.265 rejection was a
  kernel driver bug in CeraLive's own `rkvenc` patch series: `0022`'s
  `req_coverage_check()` (the ioctl-request-coverage guard) refused a well-formed
  multi-class register write MPP issues for every H.265 encode, because the write
  spans an interior gap between two adjacent register classes (`SQI`→`SCL`) that the
  original check treated as a disjoint-run attack shape. PR #9 narrowed the check
  (accept a multi-run request only when every touched class is spanned *whole*,
  never clipped), and this narrowing was verified with a hot-swapped kernel module
  on the **Rock 5B+ only** — the Orange Pi was never contacted for this fix. The
  source feeding `mpph265enc` for that verification was **`videotestsrc`, a
  synthetic GStreamer test pattern, not cerastream's real capture pipeline and not
  the FX3 camera** (the Rock had no camera attached during this test; the camera
  was on the Orange Pi, per the source notepad's own words: "Source is
  `videotestsrc` (no camera on this board — the camera is on the Orange Pi, which
  was never contacted)"). Under that setup, `mpph265enc` output at 3840×2160@60000/1001
  went from 0 bytes to a genuinely decodable HEVC stream (`ffprobe`: `codec_name=hevc`,
  `3840x2160`, `60000/1001`; a full `ffmpeg` decode exits clean), while H.264 output
  stayed byte-identical to the pre-fix baseline and the kernel's own malformed-ioctl
  security-regression suite (`class-overrun` and every other adversarial shape) still
  rejects exactly as before. **This proves the encoder itself is fixed at this exact
  geometry — it does not prove cerastream's real capture→encode pipeline produces
  valid H.265 end to end, and it says nothing about the Orange Pi.** Combined with
  (a)'s real-camera crash-survival proof on both boards, this gives high confidence
  that the full pipeline would now work end to end for H.265 on both boards once the
  kernel fix reaches a live image — but that specific real-camera, end-to-end
  H.265 re-test has **NOT been done**. It is a genuine open follow-up, not something
  this note can claim as complete; see the scope list below.

**Fix (b) is NOT a cerastream fix, and cerastream's own H.265 path never had a
defect beyond the crash-survival gap PR #116 closed.** cerastream never mis-programmed
the encoder; the VEPU580 kernel driver rejected a request MPP userspace was correct to
issue. Do not read (b) as work done in this repo — it lives entirely in
`rk3588-kernel-patches`, a sibling repo, and this note cites it only because it is the
other half of the story for anyone reading the H.265 row below.

**Correction to the §1 matrix row.** The `rk3588 … H.264 + H.265 TS | VALIDATED` row
does not name a kernel version. This campaign's investigation determined, by exclusion,
that the 2026-07-16/2026-07-20 validation predates the `rk3588-kernel-patches`
mainline/edge series entirely — that series was not re-anchored on `v7.1.7` (the first
build carrying the `rkvenc` VEPU580 driver this note discusses) until 2026-08-09, three
weeks after the 2026-07-20 evidence was recorded. The 2026-07-20 record names the same
`cerastream 2026.7.2` binary that a same-day-adjacent doc (`perf-register.md`,
2026-07-22) records running on `kernel 6.1.115-vendor-rk35xx` — the **vendor 6.1** BSP
kernel, not edge 7.1.x. So that row's H.265 pass is almost certainly a vendor-6.1-kernel
result, not an edge-kernel one; the row now says so (§1). It never validated H.265 on
the mainline/edge kernel track — that only happened here, in this campaign, on
2026-08-14.

**Scope — what this campaign DOES and does NOT validate.** Read this narrowly:

- It validates **exactly one mode** — 4K59.94 (3840×2160 @ 60000/1001) — on the
  mainline/edge `7.1.7-ceralive-rk3588` kernel track, on **two** specific boards
  (Rock 5B+, Orange Pi 5 Plus) — but the two codecs were validated to **different
  depths**, and that difference must not be flattened: H.264 got a full real-camera
  end-to-end pass (real FX3 signal → cerastream capture → encode → ffprobe-confirmed
  output) on **both** boards; H.265 got a real-camera end-to-end **crash-survival**
  pass (typed error, no crash) on **both** boards, plus a **separate, narrower,
  encoder-only** pass (synthetic `videotestsrc` → `mpph265enc` → ffprobe-confirmed
  HEVC) on the **Rock only**.
- It does **not** validate every resolution/framerate combination the platform claims
  to support. Only 4K59.94 was driven through real HDMI-RX capture end to end.
- It does **not** validate cerastream's real capture→encode pipeline producing valid
  H.265 output end to end, on either board. The only H.265 encode-level proof
  (§ "H.265" above, fix (b)) used a synthetic test-pattern source, not the real FX3
  camera, and ran on the Rock only. Re-running that proof through cerastream's real
  HDMI-RX capture pipeline, on both boards, once the kernel fix reaches a deployed
  image, is an explicit open follow-up — not something already covered here.
- It does **not** validate the **vendor 6.1 kernel** track at all — this campaign never
  touched that kernel; the vendor-kernel row correction above is an inference from
  dated evidence, not a re-run.
- It does **not** touch Jetson, which remains **DEFERRED — not currently planned**
  (§1, §3.1).
- **Historical deployment limit (2026-08-14).** The H.265 fix had merged to
  `rk3588-kernel-patches` main, not a production image. The campaign expected
  typed refusal at 4K59.94 until an edge build included it. The
  [workspace D3 decision](https://github.com/CERALIVE/ceralive/blob/b7b2a1ff5274a8817fbf2a2217b5fbd6b13371bb/AGENTS.md)
  then used prebuilt `linux-image-vendor-rk35xx`, not edge. That was not a
  vendor test or a current pin. The real-camera result here proves crash
  survival only. See [the subsequent media-island campaign](#37-media-island-campaign-2026-09-14--2026-09-20--the-rga2rga3-verdict-is-retired).

### 3.7 Media-island campaign (2026-09-14 → 2026-09-20) — the RGA2/RGA3 verdict is retired

Everything in §3.6 and the 2026-08-31 / 2026-09-01 rechecks above was measured
on the **mainline RGA path** — `rockchip-rga` exposing RGA3 (`/dev/video0`) and
RGA2 (`/dev/video1`) as V4L2 M2M endpoints, the engine selecting RGA2 because
RGA3 advertised `NM16` and could not take the receiver's buffer. That selection
seam no longer exists: the island's `multi_rga` owns all three RGA cores behind
one `/dev/rga`, the engine admits the fork's `rgaconvert` by a real NULL→READY
trial (`engine/converter_preflight.rs`), and the V4L2 RGA2 fallback is retired
(P7-CONVERTER, `docs/media-island/ledger/phase7.md`). The "RGA3 cannot, RGA2 can"
verdict in `hdmirx-negotiation.md` is therefore historical, not a live policy.

What the island images have run, with the ledger row that records it (rows live
on root branch `docs/media-island-ledger-evidence` / `docs/item28-phase7-evidence`
under `docs/media-island/ledger/`, and the per-row verdicts are collected in root
`docs/COMPLETENESS-MATRIX.md` §2.2):

| Row | Board | Result | Tuple |
|---|---|---|---|
| 4K59.94 HDMI-RX sustained capture → encode, H.265 (`RUN-28-OPI-20260914`) | Orange Pi 5+ | **PASS** — Sony FX30 3840×2160p59.94, H.265 Main, 31:00.008150 / 111,489 frames, independent full decode exit 0, converter `fallback=0 dropped=0 layout-rejections=0`; wire 10-bit → receiver 8-bit NV16 → converter 8-bit NV12 DMABuf, encoder negotiated Main not Main10 | kernel `7.2.0-ceralive-rk3588` (island series), engine source `2e803a5f`, fork `1.14.4+ceralive.3` |
| same, H.264 | Orange Pi 5+ | **PASS** — separate 875,926,968-byte recording, High 8-bit, same totals, distinct hashes | same |
| U6 cross-colour live switching, 10 cycles ≥30 s per leg | Orange Pi 5+ | **PASS 10/10** — muxed VUI followed the active leg, `negotiation_failed` 0, `encoder-restarts` unchanged | released engine `2026.9.3`, fork `.4` |
| U4 (H.264 receiver cut at 33 s) / U5 (`negotiation_failed` caps trace) | Orange Pi 5+ | U4 REPRODUCED+ROOT-CAUSED (`2c92693`, premature engine-origin SRT SHUTDOWN during NAK repair); U5 NOT-REPRODUCED ×3, external-timings qualification retained | same |
| Two-source HDMI+BRIO composition ≥10 min, six presets, forced IDR (`RUN-30-R3-OPI-20260919`) | Orange Pi 5+ | **PASS** | released `2026.9.5`, fork `.6`, librga R1 |
| 20 composition teardown cycles, real Osmo+BRIO (`task-31-rock-pip-20260919`) | Rock 5B+ | **PASS 20/20** — dma-buf and MPP occupancy back to 0 after every cycle | released `2026.9.5`, fork `.6` |
| Encoder restart observability in the real service (`task-31-rock-encoder-restarts-fault-bridge-20260920T125608Z`) | Rock 5B+ | **PASS** — `hang_task_once` → `encoder-restarts 0 -> 1 (+1), kernel-faults 0 -> 4 (+4)` logged and on the IPC status, stream continued, `NRestarts=0` | current `main`, fork PR #44 bridge, `GST_MPP_FAULT_BRIDGE=1` |
| ADR-0009 C1–C4 recovery drills + cross-process session destruction 50/50 (`task-31-rock-recovery-rerun-20260919`) | Rock 5B+ | C1/C3/C4 PASS; residual clean-floor, C2 and spool-offset cells root-caused as measurement/reference issues (PR #189, `transport-drill-20260919.md`) | released `2026.9.5`, synthetic source |
| Rock HDMI rows for the campaign above | Rock 5B+ | **NO-SOURCE** — no HDMI camera on the Rock | — |

Two things this campaign does **not** do. It does not promote
`get-capabilities.encoders[].gates."4k60"` — the wire value is still `untested`
with reason `board drill todo 36 pending`; the OPi run captured the values
(ledger row "OPi `gates."4k60"` capture — CAPTURED, not promoted") and promoting
them is an unmade engine change, so the reason string is now stale relative to the
board fact. And it does not exercise the NV12 direct-import, BGR24, NV24 or
interlaced HDMI-RX arms on a real receiver — the FX30 offers NV16, so only the
NV16-via-RGA arm is board-validated.

## 4. Decklink gap (tracked follow-up)

Decklink capture is **not supported** in cerastream. There is no `InputKind::Decklink`
variant, no pipeline builder, and no HAL profile entry for Decklink input. It is not
listed in `get-capabilities` and must not be documented as a supported source.

The n100 parity baseline is adjusted to exclude Decklink until this follow-up lands.

**Tracked follow-up:** Restore Decklink capture in cerastream — add
`InputKind::Decklink`, a source-leg builder in `crates/cerastream-core/src/sources/`,
and a HAL profile entry in `crates/cerastream-hal/src/profiles.rs`. When that work
lands, add a §3.x checklist here and update the results matrix in §1.

---

## 5. Sign-off

A platform row flips from **HW-GATED** to **VALIDATED** only when every REQUIRED
item is checked on the real board, with:

- [ ] `tests/hw-smoke.sh <platform>` → PASS (exit 0), output saved to
      `test-results/` (repo-local, gitignored — never a `../`-escaping path, Rule D).
- [ ] If a property mapping in `profiles.rs` proves wrong on hardware, fix the HAL
      (and its golden-fixture expectations) in the SAME change — do not "validate"
      around a drift.
- [ ] Update the §1 matrix and record the encoder element in the Task 37 per-board `.deb Depends`.
      Review [hardware status](../../README.md#hardware-status) and [evidence rules](../../AGENTS.md#hard-rules); update affected guidance in the same PR.
