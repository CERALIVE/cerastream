# cerastream

cerastream is the sole CeraLive streaming engine, written in Rust. It builds
typed capture graphs for HDMI and UVC cameras, encodes with the board's hardware
encoder, and ships the stream off the device over bonded SRT/SRTLA links. It also
serves the control IPC, the local preview and the audio meter. cerastream is part
of CeraLive; the user documentation lives at https://docs.ceralive.tv.

[Test pictures](docs/notes/synthetic-fallback-timing.md) [EXISTS, host tests only].
The moving ball (`a`) and colour bars (`b`) are drawn only while they are picked.
The program keeps its picture until the new one can take over. Black standby always
runs, so a lost camera is covered at once.

[Program picture confirmation](docs/agents/picture.md) [EXISTS; host tests only].
Start selects the requested camera before pictures can reach preview or
the stream. It waits for program video, not the [preview's first frame](docs/PREVIEW.md).
The first MPEG-TS program map lists video and the attached
audio tracks so players can discover both even when one starts late.
A capture Start needs a camera. Right after a replug, Start gives
[discovery](docs/agents/video-discovery.md) up to two seconds from the
request to list the cameras it names. You can still stop the attempt
or change the idle audio backend meanwhile. Another camera that takes
the same device number never stands in for the one you picked. An unused
camera that is swapped or unplugged while Start runs is left out
instead of stopping it.
If the selected USB H.264 or H.265 camera
fails negotiation, Start can check the same verified attachment once more
within the original two seconds. A slow close can use the remaining probe
time, but Start must confirm the close before opening the camera again.
If a USB camera sends no picture within two seconds of a live resolution
change, the engine opens it once more, for up to two more seconds, before the
previous settings return. Stop, or unplugging the camera, ends that wait at once.
If you switch from picture-in-picture to side by side and the next settings
change fails, the engine restores side by side.
If only the second camera is unplugged when the engine restores a layout,
the main camera stays on air while the engine waits for the second one.
You can change the encoder while the inset camera is away. The engine
reports the missing inset and keeps the main picture. Selecting the
camera Auto already put on air still lets the inset return. If you
choose another available inset camera, it appears once the pair is stable.
Choosing a different main camera in settings also keeps the layout.
The new main stays on air and the selected inset returns when ready.
If the second camera disconnects as the layout returns, the main camera
continues alone. The engine still waits for the second camera.
When you switch the second camera in a live layout, the engine keeps the
old camera connected while it waits up to two seconds for a picture from
the replacement. You can still list devices or stop the stream during the wait.
If the engine is just reopening a lost second camera, your choice goes first: it
ends that attempt, which can take up to two more seconds.
If the main camera drops out of a picture-in-picture layout, the second
camera takes over. Changing the encoder, frame rate or a size both cameras
support still lets the layout return, even with automatic camera selection.
If you pick the second camera as main in settings while it covers, it
stays main. The original camera returns in the inset. With Auto on,
you can also choose the returning camera for the inset while the second
camera covers. The second camera stays main and Auto stays on.
Using Switch instead leaves the layout and keeps the camera you switched to.
If the backup on air cannot send the capture format you request,
the engine undoes the change. This also applies after you turn off
the layout or a camera drops during an earlier change.
If the backup disconnects during the
change, a working spare takes over. With no spare, the stream stays
on black until a camera returns.
If you move the inset or choose a different camera for it while you wait,
the layout returns with your latest choice.
Even if the main camera drops just after Start, a failed settings change
can restore the second camera alone or the layout once it returns.
If a third camera covers for both, the first layout camera ready for
its role takes over after three seconds. It stays on air until the
other camera is ready for three seconds too. If a settings change fails
in the meantime, the engine restores the camera that took over, not the spare.
If you stop before that camera proves its picture, the pending settings
change cannot use the spare's old picture to go ahead.
If you change settings just after Start, the engine checks the video on
air before replacing a camera, layout, test picture or network input.
Once the video passes that check, the engine can
restore the previous settings if the new connection fails.
Once live, losing the last camera
keeps the stream on black and the camera eligible to return. That includes
unplugging it in the middle of a settings change. When the engine rolls
back that change, it can keep streaming in silence if the microphone
disappears after its first check. The camera can return before the sound.
If a settings change cannot be confirmed while the stream continues, the engine reports
`rollback_failed`, `streaming`, and `picture_unconfirmed_live`. The trial
is not saved. The next edit uses the last accepted settings. A new camera
format or capture size applies to the chosen camera, even when it was the
backup. A change on an unused input does not shorten the chosen camera's
time to start. If the camera on air fails during Apply or rollback, the
stream can show black while an open backup warms up. The engine checks
the backup's video and the send result within the original time limit.
If the picked camera disconnects while the engine restores your settings,
the engine switches to a backup. If that camera also disconnects as it
opens, the next working camera takes over. With none left, the stream
stays on black standby until a camera returns.
If a backup covers for a passthrough camera, undoing a settings change
keeps the working picture. Once the original camera has been back for
three seconds, the engine tries passthrough again.
A settings change that restarts the stream closes and reopens a USB H.264
or H.265 camera, and so does each attempt to bring a lost one back. Switching the
second camera of a live layout opens one and closes the other. The device list
keeps each camera meanwhile, unless it is unplugged or replaced by another.
A USB camera's microphone stays on the audio list. Changing resolution
does not report it as a lost camera.
The second camera uses a size and rate it offers. For example, a camera
limited to 20 fps can appear in a 30 fps stream. If you leave the size
unset, the engine uses the stream's default size to choose the second camera's mode.
For H.264 and H.265 cameras, the engine requests fractional rates such as
7.5, 23.976, 29.97, 59.94 and 119.88 fps in the form the camera plugin accepts.

[Picture shape and output locks](docs/adr/schema.md#picture-shape) [EXISTS; host tests only].
When the running engine advertises `picture-shape`, choose widescreen, vertical
or `match-feed`. Match uses a picture from the selected input, including its
pixel aspect ratio. If there is no picture, send video or choose a fixed shape.
RTMP and SRT can send audio before the first picture. If a camera is still
closing after a failed read, the stream keeps running. Retry Apply once
the camera is free.
When the stream adapts to a backup, the backup uses its own capture format.
The picked camera keeps its format for when it returns.
If you switch back to it before the automatic return, changing another
setting keeps that camera on air.
On a locked stream, automatic backup adaptation can reduce the output size
but never enlarge it. Very wide or tall pictures can have black bars in the
[preview](docs/PREVIEW.md) without changing the stream size.
When a [backup camera](docs/notes/source-mode-ceiling.md) reports a range of
frame rates, the engine can use a rate inside it. If the camera lists rates
separately, the engine chooses from that list.
An MJPEG camera that lists 29.97 fps as `30000/1001` gets that exact
fraction during capture and when Match the feed measures the picture.
The stream rate stays the same.

[Camera orientation](docs/adr/schema.md#source-orientation) [EXISTS; host tests only].
With `source-orientation`, request landscape or portrait capture on a USB
camera at Start or when opening an idle preview. This does not rotate the
picture or change the output shape. A camera may open at a lower resolution
or frame rate. Only the chosen camera keeps the preference during recovery,
even if another camera takes its old device ID first. Apply checks the
selected camera's own modes before stopping the running stream, including
when the engine chooses the camera automatically.
After a manual switch, changing the output shape keeps the camera format,
size and frame rate already on air.

On each [MJPEG camera open](docs/SOURCES.md#mjpeg-camera-open), the engine
skips incomplete or wrong-size opening pictures without extending the wait.
During [idle preview](docs/PREVIEW.md#camera-presence-during-open), a USB
H.264 or H.265 camera can lose its video node. The engine keeps it listed
while its verified USB attachment matches, not after unplug or replacement.

On both normal widescreen and locked camera streams, Apply follows the live
camera during recovery. A deliberate camera pick replaces the automatic return.
If you keep the backup and change frame rate, the camera keeps its working
capture resolution, regardless of the output shape.
If only the picked camera can handle a new size and format together,
Apply returns to it as soon as it is open beside the adapted backup.
A camera on air stays on air through a settings change, even if another
camera plugged in since has its device number.
Apply can open a newly listed camera. Clear the selection to let the engine
choose automatically. A quick switch requires an already open camera.
While camera loss leaves the program black, Apply asks you to try again and
keeps the stream waiting for a camera.

## Hardware status

Hardware support is recorded per platform and per tested tuple, never as a blanket
claim. The [per-platform hardware validation matrix](docs/notes/hardware-validation.md)
lists what has been validated and the hardware-gated runbooks, and
[adding a hardware platform](docs/adding-a-platform.md) explains the platform layers and identity detection.

## Build and test

```bash
cargo build              # build the whole workspace
cargo nextest run --all  # primary runner — unit tests + golden-fixture integrity guard
cargo test --all         # fallback runner (also covers doctests; nextest does not)
cargo clippy -- -D warnings
cargo fmt --check
scripts/check_unwrap_audit.sh  # cfg(test)-aware production unwrap gate
```

Platform prerequisites, test runners, soak settings and release packaging are in
[docs/agents/build.md](docs/agents/build.md). The full gate list that CI runs is in
[docs/agents/commands.md](docs/agents/commands.md).
The [device SRT job](docs/agents/commands.md#device-srt) checks transport and
engine tests against the release package alongside the distribution library job.

## Run

```bash
cerastream run --config <toml>     # serve the control plane + engine (the systemd unit)
cerastream check-config <path>     # validate a config (TOML or legacy INI); exit 0/1
cerastream migrate-config --in <ini> --out <toml>   # legacy ceracoder INI → native TOML
cerastream --version               # CalVer + git short SHA (e.g. 2026.6.0+7d8eae1)
```

The config format is described in [docs/config.md](docs/config.md). How the engine
runs as `cerastream.service` under systemd, including readiness, watchdog and
shutdown, is in [docs/SERVICE.md](docs/SERVICE.md).

## Architecture

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): crate map, threading model and data flow.
- [docs/CRATES.md](docs/CRATES.md): the approved crate set and the add-a-crate policy.
- [docs/PIPELINES.md](docs/PIPELINES.md): the generated pipeline catalog.
- [docs/PIPELINE-GRAPH-BUILDER.md](docs/PIPELINE-GRAPH-BUILDER.md): how the typed graph builder assembles pipelines.
- [docs/SOURCES.md](docs/SOURCES.md): capture sources and device discovery.
- [Test pattern timing](docs/notes/synthetic-fallback-timing.md): how the moving ball scales to UHD without changing the program rate.
- [Capture and output sizes](docs/agents/idle-preview-geometry-2026-07-31.md): how idle preview checks the saved mode against the camera's deliverable modes.
- [Picture shape](docs/agents/rk3588-capture-normalization-requires-the-island.md): black borders preserve input proportions on software scalers and on RK3588 with a fit-capable converter. Older plugins keep their previous behavior.
- [Joining after an encoder reset](docs/notes/keyframe-routing.md): RK3588 program encoders request fresh H.264 or H.265 headers at every IDR, independently of standby.
- [docs/PREVIEW.md](docs/PREVIEW.md): live and idle preview sizes, Annex-B decoding, continuous MSE playback and the loopback WebSocket (16 connections across all tiers).
- [docs/EGRESS.md](docs/EGRESS.md): the egress spool ring.
- [docs/adr/](docs/adr/): architecture decision records.

## Control IPC

CeraUI drives the engine over JSON-RPC 2.0 framed as NDJSON on the Unix socket
`/run/cerastream/control.sock`. The wire contract is
[docs/adr/schema.md](docs/adr/schema.md) together with
[ADR-0002](docs/adr/ADR-0002-control-ipc.md).
CeraLive's TypeScript client lives in [CeraUI](https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream).
To write your own client, implement [docs/adr/schema.md](docs/adr/schema.md);
[crates/cerastream-ipc/tests/fixtures/ipc](crates/cerastream-ipc/tests/fixtures/ipc) is the conformance corpus.

If the engine offers `prepare-start-fence`, save the socket's handle and the
engine instance before sending a keyed `prepare-start`. A fresh connection
can [fence that preparation](docs/adr/schema.md#prepare-fence) even if its
reply never arrives. This releases a pending reservation, not a live stream.

With Adaptive or AIMD, editing bitrate limits preserves the controller's
response to congestion. A higher minimum can still raise the target.

Use the audio identifiers returned by `list-devices`. PipeWire names pass
through unchanged. The [PipeWire check](docs/agents/audio-switching-phase-1-5.md)
can finish before audio arrives. Once the check closes, the program
microphone gets its own chance to deliver audio.
The engine checks [ALSA selections](docs/SOURCES.md)
when it configures capture, not when it saves a preference. It accepts
ordinary hardware and plugin names without a fixed list of models.
For RIST, specify the
relay name or IP address and port separately. If you enable disk buffering,
give cerastream a dedicated directory owned by the service account.

## Versioning

CalVer (`YYYY.MINOR.PATCH`), mirroring the CeraUI Debian package convention
([`CeraUI/docs/APT_VERSION_CONTROL.md`](https://github.com/CERALIVE/CeraUI/blob/main/docs/APT_VERSION_CONTROL.md)). All
workspace crates share one version in `[workspace.package]`; the IPC schema version is tracked
separately as `SCHEMA_VERSION` in `crates/cerastream-ipc` and in `docs/adr/schema.md`.

## Documentation

| Doc | What |
|-----|------|
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | Crate map, threading model, data flow, transition plan (4 diagrams) |
| [`docs/CRATES.md`](docs/CRATES.md) | The approved seven-crate set + the add-a-crate policy |
| [Bitrate controller](crates/cerastream-bitrate/README.md) | How Adaptive uses fractional round-trip times to recover after congestion |
| [Camera recovery](docs/notes/capture-leg-resilience.md) | Explicit Start refusals, live settings changes on the backup or standby, and the first picture required for a live return |
| [`docs/adding-a-platform.md`](docs/adding-a-platform.md) | Platform layers and identity detection: RK3588/RK3588S require the `rk3588` chip substring; other Rockchip chips resolve to Generic |
| [`docs/adr/ADR-0001-transport-boundary.md`](docs/adr/ADR-0001-transport-boundary.md) | encoder ↔ transport boundary (`appsink → libsrt FFI`, `Transport` trait) |
| [`docs/adr/ADR-0002-control-ipc.md`](docs/adr/ADR-0002-control-ipc.md) | control-IPC wire format (JSON-RPC 2.0 / NDJSON over UDS) |
| [`docs/adr/ADR-0009-transport-survivability.md`](docs/adr/ADR-0009-transport-survivability.md) | transport survivability: drop-through, RAM catch-up ring, one egress worker, and the measured recovery contract |
| [`docs/adr/schema.md`](docs/adr/schema.md) | v1 IPC message inventory |
| [`docs/boot-parity-gate.md`](docs/boot-parity-gate.md) | the cutover gate (`tests/boot-parity.sh`) |
| [`docs/notes/cloud-obs-compat.md`](docs/notes/cloud-obs-compat.md) | cloud-OBS ingest compatibility review |
| [`docs/notes/rtmp-srt-pull.md`](docs/notes/rtmp-srt-pull.md) | RTMP and SRT ingest: redials, H.265 published over RTMP, black matching the last compatible SRT picture and the returning publisher's own color labels |
| [`docs/notes/camlink.md`](docs/notes/camlink.md) | Cam Link 4K colorspace fix: in-graph YUY2 caps by USB id |
| [`docs/notes/uvc-h264.md`](docs/notes/uvc-h264.md) | UVC/DJI H.264 source: consume `libuvch264src` as a dependency |
| [`docs/notes/source-id-vocabulary.md`](docs/notes/source-id-vocabulary.md) | VideoSource-id vocabulary: why the engine rejected its own advertised ids, and the alias table that fixes it |
| [`docs/notes/hdmirx-negotiation.md`](docs/notes/hdmirx-negotiation.md) | RK3588 HDMI-RX capture negotiation: the receiver's per-chroma offering, the 8-bit capture limit, why the FX30/FX3 line offers no 4:2:0 workaround, and the RGA2/RGA3 converter verdict |
| [`docs/notes/hardware-validation.md`](docs/notes/hardware-validation.md) | Per-platform encoder validation matrix + aarch64 cross-compile + hardware-gated runbooks |
| [`docs/notes/rk3588-mpp-tee-allocation.md`](docs/notes/rk3588-mpp-tee-allocation.md) | Orange Pi preview-tee allocator loss: disproven stride-env workaround and plugin follow-up contract |
| [`docs/notes/store-and-forward.md`](docs/notes/store-and-forward.md) | Store-and-forward design: attach point, discontinuity handling, `/data` bounds, config flag, replay validation |
| [`docs/notes/gst-plugins-packaging.md`](docs/notes/gst-plugins-packaging.md) | `fallbackswitch`/gst-plugins-rs packaging decision (ship the `.so` in the cerastream `.deb`) |
| [`docs/notes/ci-cache-contract.md`](docs/notes/ci-cache-contract.md) | CI dependency-store and build-cache contract |
| [`ci/cross/README.md`](ci/cross/README.md) | aarch64 cross-compile sysroot (Docker-reproducible: gcc-aarch64 + GStreamer + libsrt) |
| [`docs/SERVICE.md`](docs/SERVICE.md) | Service and supervision: the systemd unit, readiness, watchdog, shutdown and the CLI |
| [`docs/PIPELINE-GRAPH-BUILDER.md`](docs/PIPELINE-GRAPH-BUILDER.md) | Pipeline graph builder |
| [`docs/SOURCES.md`](docs/SOURCES.md) | Sources and device discovery |
| [`docs/PREVIEW.md`](docs/PREVIEW.md) | Local preview over WebCodecs and WebRTC |
| [`docs/EGRESS.md`](docs/EGRESS.md) | RAM catch-up window, live bitrate changes and disk spooling |
| [`docs/notes/engine-behavior.md`](docs/notes/engine-behavior.md) | Engine behavior summaries carried over from the former README |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | How to build, test and send changes |

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) before you open
a pull request.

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
