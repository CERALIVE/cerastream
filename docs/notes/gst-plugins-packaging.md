# gst-plugins-rs packaging decision (`fallbackswitch`)

**Decision (Task 35):** cross-build **`gst-plugin-fallbackswitch`** from
`gst-plugins-rs` and **ship the resulting `.so` inside the cerastream `.deb`**. Do
**not** depend on a distro `gstreamer1.0-plugins-rs` package.

**Status:** `[EXISTS]` — decision recorded; the `.deb` recipe that carries it is
Task 37. This note is the binding input to that recipe's `Depends` + payload.

---

## What needs `fallbackswitch`

The live program graph is `videotestsrc/capture legs → fallbackswitch →
HAL encoder → mpegtsmux → appsink → dyn Transport`. The input switcher
(`crates/cerastream-core/src/switching/`, and the bin's `build_session` in
`crates/cerastream/src/engine.rs`) makes a `fallbackswitch` element directly:
`make("fallbackswitch")?`. The engine **fails to start** if that element is absent
(`required GStreamer element 'fallbackswitch' is not installed`), and the
availability gate (`crates/cerastream-transport/tests/check-gst-plugins.sh`) lists
`fallbackswitch|switching|required` — it is a hard, fail-closed dependency.

`fallbackswitch` is **not** in GStreamer core/base/good/bad/ugly. It ships only in
**`gst-plugins-rs`** (the Rust plugin set), element long-name *"Priority-based
input selector"*, MPL-2.0. (Task 2 PoC, §1.)

## Why not depend on a distro package

The three acquisition methods from the Task 2 PoC report (§1):

| Method | Vehicle | Verdict for the device image |
|--------|---------|------------------------------|
| A — per-plugin distro pkg (`gst-plugin-fallbackswitch`) | Arch/CachyOS | dev-host only; not Debian. |
| B — bundle `gstreamer1.0-plugins-rs` | Debian 13 / Ubuntu 24.04+ | **Not available** on the device base. |
| C — build from source, ship the `.so` | universal | **CHOSEN.** |

The device rootfs is **Debian bookworm** (Debian 12, `VERSION_ID=12` —
image-building-pipeline). **Bookworm has no `gstreamer1.0-plugins-rs` package**
(it first appears in Debian 13/trixie). Method B is therefore unavailable on the
exact base we ship, and there is no apt package on bookworm that provides
`fallbackswitch`. That eliminates a distro `Depends:` and forces Method C.

> Confirmed against the same arm64 bookworm sysroot used for the cross build
> (`ci/cross/Dockerfile.aarch64`): `apt-cache policy gstreamer1.0-plugins-rs` →
> no candidate; `gst-plugins-rs` is not in bookworm `main`.

## How the `.so` is produced (cross, reproducible)

Build only the `fallbackswitch` plugin from `gst-plugins-rs` for aarch64 with
**`cargo-c`** (the upstream-recommended way to emit a distributable plugin `.so`
with correct SONAME + install paths — Task 2 §1 Method C):

```bash
# inside the arm64 cross sysroot (ci/cross/Dockerfile.aarch64), or an equivalent
# arm64 build root with gstreamer-1.0:arm64 dev present:
cargo install cargo-c
git clone --depth 1 https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs
cd gst-plugins-rs
cargo cbuild   --release -p gst-plugin-fallbackswitch --target aarch64-unknown-linux-gnu
cargo cinstall --release -p gst-plugin-fallbackswitch --target aarch64-unknown-linux-gnu \
    --libdir /usr/lib/aarch64-linux-gnu \
    --destdir "$PWD/stage"
# -> stage/usr/lib/aarch64-linux-gnu/gstreamer-1.0/libgstfallbackswitch.so
```

Pin the `gst-plugins-rs` revision in `versions.yaml` alongside the cerastream pin
so the shipped plugin is reproducible and ABI-matched to the device GStreamer
(1.22 on bookworm). The plugin is plain Rust against the GStreamer C ABI, so it
cross-compiles in the same sysroot the engine does.

## The `.deb` consequence (input to Task 37)

The cerastream `.deb`:

1. **Payload:** installs the cross-built plugin to the GStreamer system plugin dir
   `/usr/lib/aarch64-linux-gnu/gstreamer-1.0/libgstfallbackswitch.so`, so the
   engine finds it on the default `GST_PLUGIN_SYSTEM_PATH` — **no** `GST_PLUGIN_PATH`
   override baked into `cerastream.service`.
2. **`Depends:`** the *core/base/good/bad/ugly* GStreamer runtime that provides the
   rest of the required + per-platform elements (matrix from
   `check-gst-plugins.sh` and `docs/notes/hardware-validation.md`), e.g.
   `gstreamer1.0-plugins-base`, `-good`, `-bad` (`rtmp2sink`, `mpegtsmux`),
   `-ugly` (`x264enc` generic path), plus `libsrt1.5-openssl` (transport FFI).
   It does **NOT** `Depends: gstreamer1.0-plugins-rs` (absent on bookworm).
3. **Bundled-`.so` consequence (stated honestly):** because the plugin is vendored
   into our `.deb` rather than apt-managed, **we** own its security/ABI updates —
   a GStreamer major bump on the device must be matched by a rebuilt
   `libgstfallbackswitch.so` in a new cerastream `.deb`. That is an explicit,
   accepted maintenance cost of having no upstream package on bookworm. The pin in
   `versions.yaml` makes the coupling auditable; revisit if/when the base moves to
   Debian 13 (then Method B's `gstreamer1.0-plugins-rs` becomes a clean `Depends:`
   and the bundled `.so` can be dropped).

## Per-platform encoder `Depends` (matrix-driven)

`fallbackswitch` is platform-independent (always bundled). The **encoder**
`Depends` differ per board and come from the availability matrix
(`check-gst-plugins.sh` report-only rows + `docs/notes/hardware-validation.md`):
RK3588 `mpph26xenc` (`gstreamer1.0-rockchip`/BSP), N100 `qsvh26xenc` or VA-API
(`gstreamer1.0-vaapi` / `gstreamer1.0-qsv`), Generic `x264enc`
(`gstreamer1.0-plugins-ugly`). Jetson `nvv4l2*` is DEFERRED — not currently
planned. Task 37 turns that matrix into the per-board `Depends`; this note only
fixes the `fallbackswitch` question.
