# cerastream Debian packaging

The recipe that turns the Rust engine into the first-party `cerastream` `.deb`
consumed by `image-building-pipeline` (`v2/lib/fetch-debs.sh` `REPOS`).

## Contents

| Path | Role |
|------|------|
| `systemd/cerastream.service` | `Type=notify` unit (`WatchdogSec=90`), installed to `/usr/lib/systemd/system/`. |
| `postinst` | fpm `--after-install`: one-time `ceracoder.conf` → `cerastream.toml` migration + `daemon-reload`. |
| `../.github/workflows/publish-release.yml` | CalVer build (per arch) → fpm `.deb` → signed apt repo → R2 + GitHub release. |

## What the `.deb` ships

- `/usr/bin/cerastream` — the engine binary (`cargo build --release -p cerastream`).
- `/usr/lib/<triple>/gstreamer-1.0/libgstfallbackswitch.so` — the cross-built
  `fallbackswitch` plugin from `gst-plugins-rs`. Debian bookworm has no
  `gstreamer1.0-plugins-rs`, so the plugin is **bundled** rather than depended on
  (`docs/notes/gst-plugins-packaging.md`). It lands on the default
  `GST_PLUGIN_SYSTEM_PATH`, so `cerastream.service` needs no `GST_PLUGIN_PATH`.
- `/usr/lib/systemd/system/cerastream.service` — the unit above.

## `Depends`

`srtla`, `gstlibuvch264src`, `libgstreamer1.0-0`, `libgstreamer-plugins-base1.0-0`,
`gstreamer1.0-plugins-base`, `-good`, `-bad` (`rtmp2sink`, `mpegtsmux`), `-ugly`
(`x264enc` generic path). Derived from the availability matrix in
`crates/cerastream-transport/tests/check-gst-plugins.sh` +
`docs/notes/gst-plugins-packaging.md`.

It does **not** `Depends: gstreamer1.0-plugins-rs` (absent on bookworm) and does
**not** pull a distro `libsrt`: the runtime libsrt comes from the CERALIVE `srt`
`.deb` already in the image (same as `ceracoder`), so a distro libsrt can never
shadow the fork's ABI.

## `Provides` (virtual packages)

The `.deb` declares two virtual packages via fpm `--provides`:

| Virtual | Source | Why |
|---------|--------|-----|
| `cerastream-ipc-<major>` | `PROTOCOL_VERSION` major in `crates/cerastream-ipc/src/constants.rs` (`<major>` = `2026` under CalVer) | CeraUI's `.deb` can `Depends` on the protocol major so apt refuses a cross-major IPC skew on-device (ADR-0002 §4). Derived from the single source of truth so the package name can never drift from the wire. |
| `cerastream-engine` | static | Board-agnostic engine role — the unit of **board extensibility**. A future per-board build (e.g. `cerastream-jetson`) `Provides: cerastream-engine` and uses `Conflicts`/`Replaces` to swap in within one arch dist. Board variation rides Debian `Provides`/`Conflicts` naming, **not** an apt `dists/` board axis. |

Keep both — `cerastream-engine` is additive to the existing protocol-major virtual,
not a replacement.

## postinst migration contract

On `configure`, if `/etc/ceracoder.conf` exists and `/etc/cerastream.toml` does
not, the script runs `cerastream migrate-config --in /etc/ceracoder.conf --out
/etc/cerastream.toml`. The legacy `ceracoder.conf` is **never** modified or
removed — it is left in place as the operator's historical config (`ceracoder`
itself was fully retired from the image on 2026-06-11; see
`docs/boot-parity-gate.md` §Disposition). A failed migration is a
warning, not an install failure: the engine then starts on built-in defaults until
a native config is written.

## Version

CalVer `YYYY.MINOR.PATCH`, sourced from `[workspace.package].version` in
`Cargo.toml`; the build stamps the short git SHA into `--version`
(`crates/cerastream/build.rs`). The `gst-plugins-rs` revision for the bundled
plugin is pinned in the workspace-root `versions.yaml` (`gst-plugins-rs.pin`) and
mirrored by `GST_PLUGINS_RS_REV` in the publish workflow.
