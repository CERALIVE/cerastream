# cerastream

cerastream is CeraLive’s Rust streaming engine. It captures HDMI or USB video, uses the board’s hardware encoder and sends the stream over bonded SRT/SRTLA links.

CeraUI controls the engine through a local socket. The engine also supplies the local preview and audio meter. For device setup, see the [user guides](https://docs.ceralive.tv).

[Build and test](#build-and-test) · [Hardware status](#hardware-status) · [Control IPC](#control-ipc) · [Get help](CONTRIBUTING.md#questions) · [Support CeraLive](#support-the-project)

## Build and test

Use Linux and Rust 1.92 or newer. For the engine, first check the
[native prerequisites](docs/agents/build.md#build), including GStreamer and libsrt.
Run from this checkout's root. Keep full gates and privileged hotplug checks in
isolated CI. Never let tests use real sudo or change modules on a developer host.

```bash
cargo build
cargo test -p cerastream-ipc --test audio_mix_geometry
```

The focused test checks wire formats without a camera. It does not qualify hardware.
See [CI checks](docs/agents/commands.md), [PR and release soaks](docs/agents/soak-gating-pr-fast-vs-release-full.md)
and [target-suite packaging](docs/agents/the-release-deb-is-built-in-the-target-suite.md).
A local build is not a device package.

## Hardware status

Hardware support is recorded per platform and per tested tuple, never as a blanket
claim. The [per-platform hardware validation matrix](docs/notes/hardware-validation.md)
lists what has been validated and the hardware-gated runbooks, and
[adding a hardware platform](docs/adding-a-platform.md) explains the platform layers and identity detection.

A capture Start needs a playable camera. Losing the last camera **after** Start
keeps SRT and audio running on [black standby](docs/notes/capture-leg-resilience.md#9-standby--the-last-camera-never-stops-the-picture).
Every lost camera remains eligible to return. See [what viewers see during layout changes and recovery](docs/notes/engine-behavior.md#live-camera-examples)
[EXISTS; host tests only].

## Run

Check the [config format](docs/config.md) first. These are device CLI examples,
not setup steps. Replace placeholders and use a new output path for migration.
Do not start a second engine alongside the managed service.

```bash
cerastream run --config <toml>     # serve the control plane + engine (the systemd unit)
cerastream check-config <path>     # validate a config (TOML or legacy INI); exit 0/1
cerastream migrate-config --in <ini> --out <toml>   # legacy ceracoder INI → native TOML
cerastream --version               # CalVer + git short SHA (e.g. 2026.6.0+7d8eae1)
```

See [service and CLI](docs/SERVICE.md) and [systemd readiness, watchdog and shutdown](docs/systemd-interplay.md).

## Architecture

### From camera to receiver

1. [Discovery](docs/SOURCES.md) identifies cameras and input modes. [Idle preview](docs/agents/idle-preview-geometry-2026-07-31.md) checks the saved size against what the camera can deliver.
2. The [graph builder](docs/PIPELINE-GRAPH-BUILDER.md) assembles a typed pipeline. See the [pipeline catalog](docs/PIPELINES.md) for supported combinations.
3. The encoder produces the program stream. [Egress](docs/EGRESS.md) buffers it for delivery. The [local preview](docs/PREVIEW.md) uses a separate loopback WebSocket with a 16-connection limit across tiers.

### What viewers see

- [Live program output](docs/agents/capability-contract.md#live-program-output) [PARTIAL]: changing the output size or rate keeps the camera on air. The engine scales or retimes its picture for this stream only.

[Test pictures](docs/notes/synthetic-fallback-timing.md) [EXISTS, host tests only].
The moving ball (`a`) and colour bars (`b`) are drawn only while they are picked.
The program holds its picture until the new one can take over. Switching graphs keep black standby running.
[Composition and passthrough](docs/notes/capture-leg-resilience.md#11-internal-transitions-and-suspensions) use separate recovery transitions.

- [Test pattern timing](docs/notes/synthetic-fallback-timing.md): how the moving ball scales to UHD without changing the program rate.
- [Picture shape](docs/agents/rk3588-capture-normalization-requires-the-island.md): black borders preserve input proportions on software scalers and on RK3588 with a fit-capable converter. Older plugins keep their previous behavior.
- [Joining after an encoder reset](docs/notes/keyframe-routing.md): RK3588 program encoders request fresh H.264 or H.265 headers at every IDR, independently of standby.
- [docs/PREVIEW.md](docs/PREVIEW.md): live and idle preview sizes, Annex-B decoding, continuous MSE playback and the loopback WebSocket (16 connections across all tiers).
- [Preview signaling](docs/adr/ADR-0006-webrtc-preview.md): the engine offers; the browser answers. Host ICE only by default, no shipped STUN or TURN.

## Control IPC

CeraUI drives the engine over JSON-RPC 2.0 framed as NDJSON on the Unix socket
`/run/cerastream/control.sock`. The wire contract is
[docs/adr/schema.md](docs/adr/schema.md) together with
[ADR-0002](docs/adr/ADR-0002-control-ipc.md).
CeraLive's TypeScript client lives in [CeraUI](https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream).
To write your own client, implement [docs/adr/schema.md](docs/adr/schema.md);
[crates/cerastream-ipc/tests/fixtures/ipc](crates/cerastream-ipc/tests/fixtures/ipc) is the conformance corpus.

### Starting and cancelling safely

Stop can finish while a camera or microphone removed earlier is still
closing. You can start with another device. The old device becomes
available when it closes. See [release and idle recovery](docs/notes/session-retirement.md).

Check the running engine's [capabilities](docs/agents/capability-contract.md).
[Scoped Start and Cancel](docs/adr/schema.md#0250--attempt-scoped-start-and-cancel)
require `attempt-scoped-start`. Check, prepare and Start on one socket. Never
replay Start or retry without the ID. Cancel only the matching attempt, never
substitute a global Stop. Legacy Start still works.

If the engine offers `prepare-start-fence`, save the socket's handle and the
engine instance before sending a keyed `prepare-start`. A fresh connection
can [fence that preparation](docs/adr/schema.md#prepare-fence) even if its
reply never arrives. This releases a pending reservation, not a live stream.

### Updating a client

The private `@ceraui/cerastream` client is not an npm release. Update Rust,
schema and [generated fixtures](docs/adr/schema.md#cross-language-conformance-fixtures)
together. Once on engine main, pin the fixture commit and sync the Zod mirror
in CeraUI. Old published bindings and client updates do not upgrade the installed engine.

## Live controls and transport settings

With Adaptive or AIMD, editing bitrate limits preserves the controller's
response to congestion. A higher minimum can still raise the target.

Use the audio identifiers returned by `list-devices`. PipeWire names pass
through unchanged. The [PipeWire check](docs/agents/audio-switching-phase-1-5.md)
can finish before audio arrives. Once the check closes, the program
microphone gets its own chance to deliver audio.
The engine checks [ALSA selections](docs/SOURCES.md)
when it configures capture, not when it saves a preference. It accepts
ordinary hardware and plugin names without a fixed list of models.
If a capture check cannot release its device, Start refuses to open it
again. A backend change also waits for the previous device monitor to
stop before starting another one.

For [RIST](crates/cerastream-transport/README.md#rist-simple-profile-egress-librist-ffi-behind-the-rist-feature),
use a build with `rist` enabled, not the standard release package. Specify the
relay name or IP address and port separately. If you enable disk buffering,
give cerastream a dedicated directory owned by the service account.

## Versioning

CalVer (`YYYY.MINOR.PATCH`), mirroring the CeraUI Debian package convention
([`CeraUI/docs/APT_VERSION_CONTROL.md`](https://github.com/CERALIVE/CeraUI/blob/main/docs/APT_VERSION_CONTROL.md)). All
workspace crates share one version in `[workspace.package]`; the IPC schema version is tracked
separately as `SCHEMA_VERSION` in `crates/cerastream-ipc` and in `docs/adr/schema.md`.

## Documentation

Use the [task map](docs/agents/README.md#where-to-look) for subsystem contracts.
For behavior or structure changes, update affected authoritative docs in the same PR.
Review both entries and edit only affected guidance. The [pure LOC gate](docs/agents/pure-loc-gate-legacy-debt-register-todo-6.md)
warns above 750 and fails above 1000 on touched files, subject to legacy ceilings.

See also the [architecture decisions](docs/adr/).

### Code and control

| Guide | What it covers |
| --- | --- |
| [System architecture](docs/ARCHITECTURE.md) | Crate map, threading model, data flow, transition plan (4 diagrams) |
| [Crate ownership](docs/CRATES.md) | The approved seven-crate set + the add-a-crate policy |
| [Graph builder](docs/PIPELINE-GRAPH-BUILDER.md) | Pipeline graph builder |
| [Control protocol](docs/adr/ADR-0002-control-ipc.md) | control-IPC wire format (JSON-RPC 2.0 / NDJSON over UDS) |
| [IPC schema](docs/adr/schema.md) | v1 IPC message inventory |
| [Engine service](docs/SERVICE.md) | Service and supervision: the systemd unit, readiness, watchdog, shutdown and the CLI |
| [Engine behavior](docs/notes/engine-behavior.md) | Engine behavior summaries carried over from the former README |
| [Contributing](CONTRIBUTING.md) | How to build, test and send changes |

### Cameras and hardware

| Guide | What it covers |
| --- | --- |
| [Discovery](docs/SOURCES.md) | Sources and device discovery |
| [Camera recovery](docs/notes/capture-leg-resilience.md) | Explicit Start refusals, live settings changes on the backup or standby, and the first picture required for a live return |
| [Camera timing](docs/notes/capture-leg-resilience.md#same-rate-camera-timing) | HDMI rate selection and bounded timestamp correction before frame selection |
| [Source IDs](docs/notes/source-id-vocabulary.md) | VideoSource-id vocabulary: why the engine rejected its own advertised ids, and the alias table that fixes it |
| [Cam Link 4K](docs/notes/camlink.md) | Cam Link 4K colorspace fix: in-graph YUY2 caps by USB id |
| [UVC capture](docs/notes/uvc-h264.md) | UVC/DJI H.264 and H.265: `libuvcsrc` from `gstlibuvcsrc`, including the `libuvch264src` alias |
| [HDMI negotiation](docs/notes/hdmirx-negotiation.md) | RK3588 HDMI-RX capture negotiation: the receiver's per-chroma offering, the 8-bit capture limit, why the FX30/FX3 line offers no 4:2:0 workaround, and the historical RGA2/RGA3 verdict (the island now requires `rgaconvert`) |
| [Add a platform](docs/adding-a-platform.md) | Platform layers and identity detection: RK3588/RK3588S require the `rk3588` chip substring; other Rockchip chips resolve to Generic |
| [Hardware validation](docs/notes/hardware-validation.md) | Per-platform encoder validation matrix + aarch64 cross-compile + hardware-gated runbooks |
| [Preview allocation](docs/notes/rk3588-mpp-tee-allocation.md) | Orange Pi preview-tee allocator loss: disproven stride-env workaround and plugin follow-up contract |

### Preview, delivery and recovery

| Guide | What it covers |
| --- | --- |
| [Preview](docs/PREVIEW.md) | Local preview over WebCodecs and WebRTC |
| [Egress](docs/EGRESS.md) | Program timing across live changes, RAM catch-up, bitrate changes and disk spooling |
| [Transport boundary](docs/adr/ADR-0001-transport-boundary.md) | encoder ↔ transport boundary (`appsink → libsrt FFI`, `Transport` trait) |
| [Bitrate controller](crates/cerastream-bitrate/README.md) | How Adaptive uses fractional round-trip times to recover after congestion |
| [Transport recovery](docs/adr/ADR-0009-transport-survivability.md) | transport survivability: drop-through, RAM catch-up ring, one egress worker, and the measured recovery contract |
| [Cloud OBS](docs/notes/cloud-obs-compat.md) | cloud-OBS ingest compatibility review |
| [Network inputs](docs/notes/rtmp-srt-pull.md) | RTMP and SRT ingest: redials, H.265 over RTMP, black matching the last compatible SRT picture even without a mono label, and the returning publisher's own color labels |
| [Store and forward](docs/notes/store-and-forward.md) | Store-and-forward design: attach point, discontinuity handling, `/data` bounds, config flag, replay validation |

### Building and packaging

| Guide | What it covers |
| --- | --- |
| [Boot parity](docs/boot-parity-gate.md) | the cutover gate (`tests/boot-parity.sh`) |
| [Plugin packaging](docs/notes/gst-plugins-packaging.md) | `fallbackswitch`/gst-plugins-rs packaging decision (ship the `.so` in the cerastream `.deb`) |
| [CI cache](docs/notes/ci-cache-contract.md) | CI dependency-store and build-cache contract |
| [Cross-compilation](ci/cross/README.md) | aarch64 cross-compile sysroot (Docker-reproducible: gcc-aarch64 + GStreamer + libsrt) |

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) before you open
a pull request.

## Support the Project

If cerastream powers your streams, you can support independent development and testing with different cameras and capture devices.

**[Buy me a coffee on Ko-fi](https://ko-fi.com/andrescera)** · [Donate with PayPal](https://www.paypal.com/donate/?business=7KKQS9KBSAMNE&no_recurring=0&item_name=CERALIVE+Development+Support&currency_code=USD)

Having trouble with a camera? Share the model and capture mode [on Discord](https://discord.gg/Q2bvU49yx2) to help us investigate.

## Security

Report vulnerabilities privately through GitHub private vulnerability reporting:
https://github.com/CERALIVE/cerastream/security/advisories/new. See the CeraLive
security policy: https://github.com/CERALIVE/.github/blob/main/SECURITY.md

## License

cerastream is free software, licensed under the GNU General Public License, version 3
or (at your option) any later version; see [LICENSE](LICENSE). The bitrate controller
in `crates/cerastream-bitrate` is a port of ceracoder's, Copyright (C) 2020 BELABOX
project and (C) 2026 CERALIVE, under the same license; see [NOTICE](NOTICE). The
CeraLive name and logo are not covered by this license:
https://github.com/CERALIVE/.github/blob/main/BRAND-ASSETS-NOTICE.md

## Credits

cerastream builds on the work of these projects:

- [BELABOX belacoder](https://github.com/BELABOX/belacoder), the BELABOX encoder.
- [ceracoder](https://github.com/CERALIVE/ceracoder), the C engine that cerastream replaced.
- [GStreamer](https://gstreamer.freedesktop.org/), the media framework.
- [gst-plugins-rs](https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs), which provides `fallbackswitch`.
- [SRT](https://github.com/Haivision/srt), the Secure Reliable Transport library.
