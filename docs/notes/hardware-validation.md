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

Dev-environment run (x86_64 host, GStreamer 1.28.3; no Jetson/RK3588/Intel-media
stack). The run's evidence is captured in the orchestration evidence store outside
this repo; the commands in §2–§3 regenerate it standalone.

| Platform | Target / encoder | aarch64 cross | Emulated boot | HW property mapping | HW real encode | Status |
|----------|------------------|---------------|---------------|---------------------|----------------|--------|
| `generic` | x86/arm64 · `x264enc` (H.264) | ✅ builds | ✅ qemu `--version` | ✅ props verified | ✅ 503 KB H.264 TS | **VALIDATED** (x86) |
| `jetson` | aarch64 · `nvv4l2h265enc`/`nvv4l2h264enc` | ✅ builds | ✅ qemu `--version` | ⛔ board-gated | ⛔ board-gated | **HW-GATED** |
| `rk3588` | aarch64 · `mpph265enc`/`mpph264enc` | ✅ builds | ✅ qemu `--version` | ⛔ board-gated | ⛔ board-gated | **HW-GATED** |
| `n100` | x86_64 · `qsvh265enc`/`qsvh264enc` (VA-API) | n/a (x86) | n/a | ⛔ board-gated | ⛔ board-gated | **HW-GATED** |

`tests/hw-smoke.sh all` → `MATRIX SUMMARY: passed=1 gated=3 failed=0`.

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

### 3.1 Jetson (`nvv4l2*`, NVMM, bits/second) — REQUIRED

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

- [ ] **Property mapping:** `gst-inspect-1.0 mpph265enc` / `mpph264enc` expose
      every claimed property + `bitrate` (`tests/hw-smoke.sh rk3588` Phase A).
- [ ] **In-encoder scale:** the `width`/`height` props are accepted on
      `mpph265enc` (the HAL relies on the encoder scaling, with an empty convert
      chain) — confirm output resolution matches `width=1920 height=1080`.
- [ ] **Real encode (H.265 default):**
      ```
      gst-launch-1.0 -e videotestsrc num-buffers=30 ! videoconvert ! videoscale ! \
        video/x-raw,width=640,height=480,framerate=30/1 ! videoconvert ! \
        video/x-raw,format=NV12 ! mpph265enc zero-copy-pkt=0 qp-max=51 gop=120 \
        width=1920 height=1080 bitrate=4000000 ! h265parse ! mpegtsmux ! \
        filesink location=test-results/hw-smoke/rk3588-h265.ts
      ffprobe -hide_banner test-results/hw-smoke/rk3588-h265.ts   # -> hevc, non-empty
      ```
- [ ] **H.264 path:** `tests/hw-smoke.sh rk3588 --codec h264`.
- [ ] **Live capture:** real HDMI source, clean 60 s encode.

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

---

## 4. Sign-off

A platform row flips from **HW-GATED** to **VALIDATED** only when every REQUIRED
item is checked on the real board, with:

- [ ] `tests/hw-smoke.sh <platform>` → PASS (exit 0), output saved to
      `test-results/` (repo-local, gitignored — never a `../`-escaping path, Rule D).
- [ ] If a property mapping in `profiles.rs` proves wrong on hardware, fix the HAL
      (and its golden-fixture expectations) in the SAME change — do not "validate"
      around a drift.
- [ ] Update §1 matrix + the cerastream `README.md`/`AGENTS.md` status line, and
      record the encoder element in the Task 37 per-board `.deb Depends`.
