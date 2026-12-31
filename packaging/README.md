# cerastream Debian packaging

The recipe that turns the Rust engine into the first-party `cerastream` `.deb`
consumed by `image-building-pipeline` (`v2/lib/fetch-debs.sh` `REPOS`).

## Contents

| Path | Role |
|------|------|
| `systemd/cerastream.service` | `Type=notify` unit (`WatchdogSec=90`, `KillMode=process`), installed to `/usr/lib/systemd/system/`. |
| `postinst` | fpm `--after-install`: legacy migration or native config seed + `daemon-reload`. |
| `cerastream.toml.example` | Commented reference config (the `/etc/cerastream.toml` schema, every key optional). Documents the additive `[platform] hardware` selector and the `[audio] backend` capture-backend switch. |
| `mic-ucm/` | Private virtual use-case profile for a verified ALSA source; not a system PCM alias or a device enablement. |
| `tests/killmode-helper-survival/` | Hardware-free systemd probe proving the unit's `KillMode` lets libuvc's reattach helper finish its repair. Manual — CI containers have no systemd. |
| `../.github/workflows/publish-release.yml` | CalVer build (per arch) → fpm `.deb` → clean-container install smoke → signed apt repo → R2 + GitHub release. |

## Why the unit is `KillMode=process`

`mixed` SIGKILLs every process left in the unit cgroup once the main process is
gone. libuvc's kernel-driver reattach helper is one of them: it double-forks and
`setsid()`s (so it leaves the process group) but nothing moves it out of the
cgroup, and killing it mid-repair leaves both UVC interfaces bound to no driver
until the camera is physically replugged.
Measured 0/15 repairs under `mixed` and 15/15 under `process`; reproduce with
`tests/killmode-helper-survival/probe.sh`. `package-contract.sh` fails the build
if the directive ever changes back.

GStreamer runs in engine threads and the SRTLA sender runs in a separate unit.
The engine can also start children. `KillMode=process` does not clean them up
when the engine exits:

- The engine supervises `probe-encoder` for five seconds or until the session
  build deadline, whichever comes first. Only a running engine can enforce this
  deadline and kill and reap the probe.
- The audio card re-enumeration helper runs under `/usr/bin/timeout` with the
  time left in the three-second audio preflight budget.
- The microphone observer runs `pw-dump` under `/usr/bin/timeout` with the
  time left before the observation deadline.

## What the `.deb` ships

- `/usr/bin/cerastream` — the engine binary, built
  `cargo build --release --locked -p cerastream --features webrtc`. The `webrtc`
  feature is the ONLY non-default feature the release build turns on; `rist` is
  **not** enabled in the shipped `.deb`.
- `/usr/lib/<triple>/gstreamer-1.0/libgstfallbackswitch.so` — the cross-built
  `fallbackswitch` plugin from `gst-plugins-rs`. The target suite has no
  `gstreamer1.0-plugins-rs`, so the plugin is **bundled** rather than depended on
  (`docs/notes/gst-plugins-packaging.md`). It lands on the default
  `GST_PLUGIN_SYSTEM_PATH`, so `cerastream.service` needs no `GST_PLUGIN_PATH`.
- `/usr/lib/systemd/system/cerastream.service` — the unit above.
- `/usr/share/cerastream/mic-ucm/` — the engine's exact verified ALSA profile.
  The unit sets `ALSA_CONFIG_UCM2` for the entire engine process, not
  `ALSA_CONFIG_PATH`. Only the guarded ALSA source requests this virtual
  manager in the stock image. An in-process site plugin that uses UCM
  would also see this search root; separate WirePlumber policy is unchanged.
  Qualification must check the actual package owners, modes, unit/drop-ins,
  service UID, libasound ABI, and profile accessibility before enabling a tuple.
- `/usr/share/cerastream/cerastream.toml.example` — package-owned default used to seed
  `/etc/cerastream.toml` on a fresh install.

## Where the `.deb` is built

The whole `build` matrix runs **inside `debian:${TARGET_SUITE}-slim`** on a
native-architecture runner, not on the runner's own Ubuntu. Linking against the
runner can import symbols unavailable on the device. The suite reaches the job's
`container:` through a `resolve-suite` prepare job that reads
[`../ci/cross/target-suite.env`](../ci/cross/target-suite.env) and publishes it as a
job **output** — GitHub selects `container:` before the first step runs, so a same-job
`$GITHUB_ENV` export is structurally too late, and a workflow `env:` block cannot read
a file at all. The same file carries the ABI-matched `gst-plugins-rs` pin, because the
bundled `fallbackswitch` links the suite's own GStreamer: `ci/check-gst-rev.sh` fails
the build if the plugin tag's minor and `GST_RUNTIME_MINOR` disagree, or if any
workflow re-spells the pin as a literal. The runners stay `ubuntu-latest` /
`ubuntu-24.04-arm` — only the userland moves, never the architecture.

## Upgrading with CeraUI

Older CeraUI versions can report a live stream as stopped. The engine declares
`Breaks: ceralive-device (<< 2027.1.0)` so APT cannot keep an older CeraUI
configured alongside it. CeraUI already depends on the engine. Using `Breaks`
instead of a reverse dependency lets a fresh image install the engine first.

On devices with CeraUI, wait for both packages to reach APT and run
`apt install --no-remove cerastream ceralive-device`. Roll back both together.
The release smoke test reads `Breaks` and `Depends` from each built `.deb`.

## `Depends`

`libc6 (>= <GLIBC_FLOOR>)` — the glibc floor of the suite the `.deb` was built in,
read from [`../ci/cross/target-suite.env`](../ci/cross/target-suite.env). fpm emits
**no** libc6 dependency of its own, so without this line apt
will happily install an engine whose symbols the device cannot resolve, and the
failure surfaces as a service crash-loop rather than a refused install. The release
build additionally runs [`../ci/check-glibc-floor.sh`](../ci/check-glibc-floor.sh)
over `/usr/bin/cerastream` **and** the bundled `libgstfallbackswitch.so` before
packaging, because a plugin is `dlopen`'d by GStreamer and an over-ceiling import
there produces no package-manager warning at all.

After packaging, [`../tests/ci/deb-install-smoke.sh`](../tests/ci/deb-install-smoke.sh)
starts a fresh native-architecture container for the declared target suite. It
installs the suite dependencies and checksum-pinned CeraLive SRT artifact, then
checks `cerastream --version` plus `gst-inspect-1.0` for `fallbackswitch`,
`appsrc`, and `appsink`. The UVC
source package is absent from Debian and irrelevant to these load-only checks, so it
is the intentionally ignored first-party dependency.

Then, in the order the fpm call declares them: `gstreamer1.0-libuvcsrc (>> 2026.9.0)`,
`libsrt1.5-ceralive`, `libgstreamer1.0-0`,
`libgstreamer-plugins-base1.0-0`, `gstreamer1.0-plugins-base`, `-good`, `-bad`
(`rtmp2sink`, `mpegtsmux`, plus `webrtcbin`/`dtls`/`srtp` for the WebRTC preview
tier), `-ugly` (`x264enc` generic path), and **`gstreamer1.0-nice`** (libnice's
GStreamer plugin — `nicesrc`/`nicesink`, the ICE agent `webrtcbin` needs; a
*separate* Debian package, not part of `-bad`). Derived from the availability matrix
in `crates/cerastream-transport/tests/check-gst-plugins.sh` +
`docs/notes/gst-plugins-packaging.md`.

The PipeWire program-recovery bridge requires `appsrc` and
`appsink`, both supplied by `gstreamer1.0-plugins-base`. They are required
rows in the availability matrix, and the clean-container `.deb` smoke inspects
both so broad package membership cannot hide image/runtime drift.

The WebRTC preview media path (ADR-0006 §7/§8) requires five elements the device
image must pass `gst-inspect-1.0` for: `webrtcbin` (`-bad`), `nicesrc`
(`gstreamer1.0-nice`), `dtlssrtpenc` (`-bad` `dtls`), `srtpenc` (`-bad` `srtp`), and
`rtph264pay` (`-good`). The `.deb` is built `--features webrtc` (WebRTC is the
primary preview tier for Wave P); a missing element degrades a WebRTC session to a
typed `webrtc-failed` and the client ladder falls back to MSE, but the image
assertion list is a blocking CI/board gate so the gap is caught before the field.

The portable UVC H.264/H.265 source is depended on by its **Debian package
name** `gstreamer1.0-libuvcsrc` (the GStreamer-plugin naming convention emitted by
`gstlibuvcsrc/.github/workflows/publish-release.yml`), **not** the repo name
`gstlibuvcsrc` — depending on the repo name is unsatisfiable (no package by that
name is ever produced). It is a separately-published first-party `.deb` (it ships its
own pinned `libuvc` fork) resolved from apt.ceralive.tv at app-layer install; it is
deliberately **not** bundled into this `.deb` — bundling would duplicate the standalone
plugin `.so` + `libuvc.so` and cause a dpkg file-conflict.

The plugin must be newer than 2026.9.0. With that release, a start on a camera that
answers nothing never returns. `package-contract.sh` checks that the package refuses it
and still accepts test packages built from the plugin's main (`2026.9.0+<label>`). A
package versioned `0.0.0`, as the plugin's own pull request builds are, is refused too.

Publish and serve a newer plugin before releasing an engine with this dependency.
The producer provides/replaces the old package name for existing engine packages.
Runtime factory aliases and persisted pipeline IDs are unchanged by this rename.

The release build compiles against the headers, `srt.pc`, and shared library extracted
from the checksum-pinned `libsrt1.5-ceralive` release package. The pin and installer live
in `ci/cross/ceralive-srt.env` and `ci/cross/install-ceralive-srt.sh`; the arm64 cross
build consumes the same artifact. No sibling checkout or Debian SRT development package
participates in release builds.

Build hosts also install GnuTLS development metadata because the fork's `srt.pc`
publishes GnuTLS and Nettle as private requirements. The SRT headers and library
still come exclusively from `libsrt1.5-ceralive`.

It does **not** `Depends: gstreamer1.0-plugins-rs` (absent in the target suite; the
`fallbackswitch` `.so` is bundled), and it does **not** `Depends: srtla` — the bonding
sender is a separate unit the engine reaches over a loopback SRT socket (ADR-0001 §b),
so it is an image-composition concern, not a package relation of this `.deb`. The engine dynamically links `libsrt.so.1.5`
(ADR-0001), so the `.deb` `Depends: libsrt1.5-ceralive`. This first-party package
is built from the CeraLive SRT fork and provides the GnuTLS-compatible SONAME alias
that GStreamer needs, ensuring the plugin and direct FFI resolve one shared object.

The RK3588 `mpp*` encoder's bitrate control requires the image's
`gstreamer1.0-rockchip-ceralive` fork, whose GObject property is `bitrate`; it is
not compatible with stock Radxa `gstreamer1.0-rockchip1`, which exposes `bps`.
This is **not** an apt `Depends` change: like PipeWire, the board-specific package
belongs to the image layer so this `.deb` remains board-agnostic. Unlike the
PipeWire mismatch, the current failure is not graceful — starting a stream on a
stock-package board panics with `property 'bps' of type 'GstMppH264Enc' not found`.
Graceful mismatch handling is a separate follow-up, not a packaging change here.

## `Provides` (virtual packages)

The `.deb` declares two virtual packages via fpm `--provides`:

| Virtual | Source | Why |
|---------|--------|-----|
| `cerastream-ipc-1` | The `/1` major of `PROTOCOL_VERSION` (`cerastream-ipc/1`) in `crates/cerastream-ipc/src/constants.rs`, not the release CalVer | CeraUI's `.deb` can depend on the protocol major so apt refuses a cross-major IPC skew on-device (ADR-0002 §4). |
| `cerastream-engine` | static | Board-agnostic engine role — the unit of **board extensibility**. A future per-board build (for example an RK3588 variant) `Provides: cerastream-engine` and uses `Conflicts`/`Replaces` to swap in within one arch dist. Board variation rides Debian `Provides`/`Conflicts` naming, **not** an apt `dists/` board axis. Jetson variants are DEFERRED — not currently planned. |

Keep both — `cerastream-engine` is additive to the existing protocol-major virtual,
not a replacement.

## postinst migration contract

On `configure`, if `/etc/ceracoder.conf` exists and `/etc/cerastream.toml` does
not, the script runs `cerastream migrate-config --in /etc/ceracoder.conf --out
/etc/cerastream.toml`. The installer leaves an existing native config alone.
Migration writes a sibling file and renames it only after the full document is
written. The legacy `ceracoder.conf` is **never** modified or removed. If migration
fails, the installer warns and seeds the packaged default if the native file
is still absent.

## Config template + `[platform]` hardware selector

`cerastream.toml.example` is the commented reference for `/etc/cerastream.toml`
(every key optional; validate a real config with `cerastream check-config <path>`).

It documents the additive `[platform]` section (Todo 38):

```toml
[platform]
hardware = "rk3588"   # rk3588 | n100 | generic; jetson is DEFERRED — not currently planned
```

Leave the section out to let the engine **auto-detect** the board at start — it
probes `/proc/device-tree/compatible` first (the reliable SoC marker, e.g.
`rockchip,rk3588`), falls back to `/proc/device-tree/model` and then DMI for N100,
and fails safe to the `generic` (software) profile on an unknown/unreadable host
(never a guessed hardware profile). Set it only to pin the platform explicitly; an
unknown value fails `check-config` and, when an override is set, the engine logs a
startup warning naming both the forced and the auto-detected kind. The accepted
vocabulary mirrors CeraUI's `setup.hw` string space.

## Audio capture backend

The template also documents the `[audio]` section:

```toml
[audio]
backend = "alsa"   # alsa | pipewire
```

Two values, and the difference is device **sharing**. `alsa` hands out one capture
handle per card, so the always-on meter sidecar and the program audio leg cannot
hold the same device at once and the engine arbitrates them with the ADR-0007
ownership lease. `pipewire` lets the daemon multiplex the device, so both open the
same target concurrently and every exclusivity arm of that lease is bypassed —
`docs/adr/ADR-0010-pipewire-capture.md` §1.1 classifies each rule.

The section is optional and the default is `pipewire` as of the trixie release,
which the board drill proved end to end on RK3588. `alsa` remains fully supported
and is the rollback hatch: set it, reboot, and the engine returns to the
single-handle lease path. The persisted device vocabulary is identical on both arms
(`hw:CARD=<id>`, `plughw:CARD=<id>,DEV=0`, bare card ids), resolved to a live
PipeWire node on the pipewire arm, so flipping either way needs no operator
reconfiguration.

`backend = "pipewire"` needs `pipewiresrc` in the image (`gstreamer1.0-pipewire`),
which this `.deb` does **not** `Depends` on — the image installs it as a platform
package, and a hard dependency would pull the daemon onto any host that installs the
engine regardless of configuration.
Absent the factory, a PipeWire-configured graph fails construction typed
(`GraphError::AudioBackendUnavailable`) and never silently falls back to ALSA, and
the engine withholds the `pipewire-capture` feature token so a consumer gates
closed. Wiring the image half is an `image-building-pipeline` change.

## Version

CalVer `YYYY.MINOR.PATCH`, sourced from `[workspace.package].version` in
`Cargo.toml`; the build stamps the short git SHA into `--version`
(`crates/cerastream/build.rs`). A release supplies the validated full commit as
`CERASTREAM_RELEASE_SHA`; unresolved or mismatched git state fails the build, and
the workflow checks the resulting output exactly before packaging. The same SHA is
claimed atomically as a protected `v*` tag; an existing tag or release fails before
the claim or asset upload. The workflow downloads every draft asset and byte-compares
it with the local artifact, publishes under immutable-release enforcement, then
verifies the public tag again before dispatching the APT reindex.
The immutable `v2026.8.6` split-source incident and the complete contract are in
[`../docs/notes/release-integrity.md`](../docs/notes/release-integrity.md). The
`gst-plugins-rs` revision for the bundled
plugin lives in [`../ci/cross/target-suite.env`](../ci/cross/target-suite.env)
alongside the target suite, because the plugin links that suite's GStreamer —
`ci/check-gst-rev.sh` fails the build if the tag's minor and `GST_RUNTIME_MINOR`
disagree, or if any workflow re-spells the pin.
