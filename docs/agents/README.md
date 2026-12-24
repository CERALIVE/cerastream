# Preserved agent contracts

Read the contract for the subsystem you touch before making a change.
Original text is preserved; dated qualification limits remain in force.

| Original heading | Contract | Governed paths / scope |
|---|---|---|
| Program picture [EXISTS] | [picture.md](picture.md) | Start, Apply, rollback, loss and returning cameras |
| JOURNAL SEVERITY [EXISTS] | [journal-severity.md](journal-severity.md) | `crates/cerastream-core/src/journal_level.rs`, binary startup, production stderr diagnostics |
| Preamble | [overview.md](overview.md) | `../AGENTS.md`, `engine/egress.rs`, `engine/retirement.rs` |
| ROLE IN THE GROUP | [role-in-the-group.md](role-in-the-group.md) | ` / `, `@ceraui/cerastream`, `CERALIVE/cerastream`, `src/engine.rs`, `tests/crash_restart.rs`, `tests/e2e_stream.rs` |
| STRUCTURE | [structure.md](structure.md) | Subsystem contract described in this section |
| COMMANDS | [commands.md](commands.md) | `.github/workflows/ci.yml`, `scripts/check_loc.py`, `scripts/tests`, `ceraui-client-live` |
| PLATFORM LAYER MODEL [EXISTS] | [adding-a-platform.md](../adding-a-platform.md) | `crates/cerastream-hal/src/platform/`, `crates/cerastream/src/engine/platform_plan.rs`, `crates/cerastream/src/engine/hardware.rs`, `crates/cerastream/tests/platform_branch_ratchet.rs` |
| BUILD | [build.md](build.md) | ` (1081 tests, 1078 run / 3 ignored). `, `.config/nextest.toml`, `@types/bun`, `docs/notes/transport-bitrate-feedback.md`, `engine/lifecycle.rs::spawn_threads`, `engine/pipeline.rs::bitrate_loop`, `preview/webrtc/ice.rs::WebrtcConsumer`, `preview/webrtc/ws.rs` |
| CAMERA DISCOVERY [PARTIAL] | [video-discovery.md](video-discovery.md) | `gst_startup.rs`, `engine/video_discovery`, `DeviceRegistry` |
| PURE-LOC GATE + LEGACY DEBT REGISTER (Todo 6) | [pure-loc-gate-legacy-debt-register-todo-6.md](pure-loc-gate-legacy-debt-register-todo-6.md) | ` remains the coordinator/facade that dispatches to the `, `docs/PIPELINES.md`, `docs/media-island/ledger/phase7.md`, `docs/notes/static-quality-audit.md`, `engine/preview.rs`, `engine/session.rs`, `graph/builder.rs`, `graph/builder/tests.rs` |
| CI CACHE CONTRACT | [ci-cache-contract.md](ci-cache-contract.md) | `.ceraui-src/bun.lock`, `docs/notes/ci-cache-contract.md`, `tests/ci/workflow-cache-contract.sh`, `~/.bun/install/cache`, `~/.cargo/git`, `~/.cargo/registry` |
| THE RELEASE `.deb` IS BUILT IN THE TARGET SUITE [EXISTS] | [the-release-deb-is-built-in-the-target-suite.md](the-release-deb-is-built-in-the-target-suite.md) | ` / `, `/github/home`, `/usr/bin/cerastream`, `actions/checkout`, `bash ci/check-gst-rev.sh`, `ci/check-glibc-floor.sh`, `ci/check-release-integrity.sh version`, `ci/cross/target-suite-lib.sh` |
| SOAK GATING (PR-fast vs release-full) | [soak-gating-pr-fast-vs-release-full.md](soak-gating-pr-fast-vs-release-full.md) | ` / `, `tests/common/mod.rs`, `tests/e2e_stream.rs`, `tests/store_and_forward.rs` |
| WHERE TO LOOK | [where-to-look.md](where-to-look.md) | ` (engine/tests), `, ` (real ALSA card / display name, generic-label filtered, `, ` / `, ` / gst-plugins-rs packaging decision (the `, ` API + budget/free-space; `, ` cap/lifecycle · `, ` for HDMI/onboard/BT/test sources, and a `, ` from driver/bus hints), and ` |
| PROGRAM AUDIO, PER-TRACK MIXING AND LIVE INPUT CONTROLS | [audio-switching-phase-1-5.md](audio-switching-phase-1-5.md) | `engine/audio.rs`, `engine/audio_mix.rs`, `engine/audio_mix/`, `engine/network.rs`, `engine/tests/audio_mix.rs`, `crates/cerastream-core/tests/avsync_audio_switch.rs` |
| CAPABILITY CONTRACT [PARTIAL] | [capability-contract.md](capability-contract.md) | ` / `, `0/1`, `2147483647/1`, `60000/1001`, `; B/SMPTE is explicitly `, `cerastream-core/src/graph/spec.rs`, `cerastream-hal/src/source_kinds.rs`, `crates/cerastream-hal/src/types.rs` |
| HDMI-RX EDID PROFILES ARE A TRANSACTION (2026-09-05) [EXISTS — code only, unrun on a board] | [hdmi-rx-edid-profiles-are-a-transaction-2026-09-05.md](hdmi-rx-edid-profiles-are-a-transaction-2026-09-05.md) | ` / `, `/data/ceralive/hdmirx.conf`, `engine/tests/hdmirx.rs` |
| DELIVERABLE MODES (UVC cameras) | [deliverable-modes-uvc-cameras.md](deliverable-modes-uvc-cameras.md) | `/dev/videoN`, `100 / 1500 / 5000`, `3840x2160@60/50/48`, `crates/cerastream-core/src/sources/spec.rs`, `crates/cerastream-ipc/src/constants.rs`, `crates/cerastream-transport/src/srt.rs::set_fec_filter`, `crates/cerastream-transport/src/srt.rs::set_latency_flag`, `docs/notes/hardware-validation.md` |
| SAME-CODEC PASSTHROUGH (Todo 16) [EXISTS] | [same-codec-passthrough-todo-16.md](same-codec-passthrough-todo-16.md) | Subsystem contract described in this section |
| SRT CONNECT TIMEOUT (per-role `SRTO_CONNTIMEO`) [EXISTS] | [srt-connect-timeout-per-role-srto-conntimeo.md](srt-connect-timeout-per-role-srto-conntimeo.md) | ` (reason 16), surfacing to CeraUI/the operator as `, `/usr/include/srt/srt.h`, `@ceraui/cerastream`, `SRTO_CONNTIMEO = 36, // Connect timeout in msec. Caller default: 3000`, `crates/cerastream/src/engine/lifecycle.rs`, `crates/cerastream/src/run.rs` |
| CAPTURE-LEG BUS ERRORS (post-splice degrade, 2026-07-27) [EXISTS] | [capture-leg-bus-errors-post-splice-degrade-2026-07-27.md](capture-leg-bus-errors-post-splice-degrade-2026-07-27.md) | ` / `, `/dev/video0`, `capture_resilience/loss_policy.rs`, `capture_resilience/recovery_lanes.rs`, `docs/notes/capture-leg-resilience.md`, `engine/capture.rs::classify_capture_probe_outcome`, `engine/capture_rebind/bus_error.rs`, `engine/tests/capture_resilience.rs` |
| RK3588 CAPTURE NORMALIZATION REQUIRES THE ISLAND [EXISTS] | [rk3588-capture-normalization-requires-the-island.md](rk3588-capture-normalization-requires-the-island.md) | ` / `, `/dev/rga`, `capture/probe_caps.rs`, `capture_rebind/source_change.rs`, `docs/notes/capture-dmabuf-allocation.md`, `docs/notes/capture-leg-resilience.md`, `docs/notes/hdmirx-negotiation.md`, `docs/notes/synthetic-fallback-timing.md` |
| RK3588 COMPOSITION IS A DISTINCT SESSION MODE [EXISTS] | [rk3588-composition-is-a-distinct-session-mode.md](rk3588-composition-is-a-distinct-session-mode.md) | `docs/notes/capture-leg-resilience.md`, `docs/notes/composition-lifecycle.md` |
| THE SECONDARY'S SESSION RATE IS A CEILING, NOT A PIN (2026-09-22) [EXISTS — board-verified on an Orange Pi 5+] | [the-secondary-s-session-rate-is-a-ceiling-not-a-pin-2026-09.md](the-secondary-s-session-rate-is-a-ceiling-not-a-pin-2026-09.md) | `/dev/video1`, `3840x2160@60000/1001`, `60000/1001`, `docs/notes/source-mode-ceiling.md`, `image/jpeg,width=3840,height=2160,framerate=60000/1001` |
| A COMPOSITION PRIMARY LOSS IS ONE FAULT, NOT ONE PER LEG (2026-09-19) [EXISTS — host-verified, physical cable test still owed] | [a-composition-primary-loss-is-one-fault-not-one-per-leg-2026.md](a-composition-primary-loss-is-one-fault-not-one-per-leg-2026.md) | `/dev/video0`, `capture_rebind/bus_error.rs` |
| CAPTURE LOSS NEVER STOPS THE PICTURE: STANDBY, SUSPENSIONS, INTERNAL TRANSITIONS [EXISTS — host-verified; board rows per todo 17, all 16 OWED, no board access this execution] | [capture-loss-never-stops-the-picture-standby-suspensions-int.md](capture-loss-never-stops-the-picture-standby-suspensions-int.md) | `capture/source_mode.rs::resolve_source_mode`, `capture_resilience/loss_policy.rs::plan_capture_loss`, `capture_resilience/recovery_lanes.rs`, `engine/build.rs::add_synthetic_legs`, `engine/intent.rs::IntentState`, `engine/internal_transition.rs`, `engine/tests/capture_failover_matrix.rs`, `source_width/height/framerate` |
| PREVIEW TEE vs. MPP ENCODER POOL (RK3588 librga stride pad, 2026-07-27) [EXISTS] | [preview-tee-vs-mpp-encoder-pool-rk3588-librga-stride-pad-202.md](preview-tee-vs-mpp-encoder-pool-rk3588-librga-stride-pad-202.md) | ` / `, `docs/notes/hardware-validation.md`, `videoconvert ! video/x-raw,format=NV12` |
| UVC DEVICE SELECTION (`libuvch264src` index, 2026-07-27) [EXISTS] | [uvc-device-selection-libuvch264src-index-2026-07-27.md](uvc-device-selection-libuvch264src-index-2026-07-27.md) | ` / `, `/dev/video0`, `/dev/video3`, `/dev/videoN`, `/sys/bus/usb/devices` |
| LIBUVC-HELD DEVICES (the engine's own open is not an unplug, 2026-07-27) [EXISTS] | [libuvc-held-devices-the-engine-s-own-open-is-not-an-unplug-2.md](libuvc-held-devices-the-engine-s-own-open-is-not-an-unplug-2.md) | ` — is a libuvc-side teardown fix (CeraLive/libuvc: `, `/dev/videoN`, `docs/notes/capture-leg-resilience.md`, `engine/held_devices.rs`, `engine/tests/capture_resilience.rs`, `image/jpeg`, `video/x-h264` |
| CAPTURE NODE LOSS (driver bound, node gone — Task 41) [PARTIAL — detection ships, recovery ships DISABLED] | [capture-node-loss-driver-bound-node-gone-task-41.md](capture-node-loss-driver-bound-node-gone-task-41.md) | `/dev/video*`, `/dev/video3`, `/dev/video4`, `/sys/bus/usb/devices`, `/sys/class/video4linux`, `6-1.3/authorized`, `6-1/authorized`, `CeraUI packages/cerastream/src/errors.ts` |
| PREVIEW LATE JOINERS + THE IDLE PREVIEW'S OWN DEVICE (2026-07-27) [EXISTS] | [preview-late-joiners-the-idle-preview-s-own-device-2026-07-2.md](preview-late-joiners-the-idle-preview-s-own-device-2026-07-2.md) | `/dev/video1`, `preview/server.rs` |
| IDLE AUDIO METER CAPTURE RELEASE AND BUS DRAIN (2026-07-29) [EXISTS — BOTH ARMS] | [idle-audio-meter-capture-release-and-bus-drain-2026-07-29.md](idle-audio-meter-capture-release-and-bus-drain-2026-07-29.md) | `crates/cerastream-core/src/preview/audio_meter.rs` |
| A STUCK SIDECAR RELEASE IS QUARANTINED, NEVER ABANDONED (2026-09-21) [EXISTS] | [a-stuck-sidecar-release-is-quarantined-never-abandoned-2026.md](a-stuck-sidecar-release-is-quarantined-never-abandoned-2026.md) | ` / `, `2026-09-20/21`, `crates/cerastream-core/src/preview/idle/live.rs::IdlePreviewPipeline`, `crates/cerastream-core/src/preview/meter_sidecar.rs`, `crates/cerastream/src/engine/audio_meter/quarantine.rs`, `crates/cerastream/src/engine/preview_leg.rs`, `engine/audio_meter.rs` |
| THE IDLE METER'S DELIVERY CONFIRMATION IS ROLLING, NOT STICKY (2026-08-31) [EXISTS] | [the-idle-meter-s-delivery-confirmation-is-rolling-not-sticky.md](the-idle-meter-s-delivery-confirmation-is-rolling-not-sticky.md) | `engine/audio_meter.rs` |
| AN INGEST SOURCE'S PROGRAM AUDIO CARRIES THE TAP TOO (2026-08-30) [EXISTS] | [an-ingest-source-s-program-audio-carries-the-tap-too-2026-08.md](an-ingest-source-s-program-audio-carries-the-tap-too-2026-08.md) | Subsystem contract described in this section |
| A STREAM LAUNCH RESERVES ITS ALSA CARD (2026-07-30) [EXISTS, as the ADR-0007 §14 barrier] | [a-stream-launch-reserves-its-alsa-card-2026-07-30.md](a-stream-launch-reserves-its-alsa-card-2026-07-30.md) | `engine/lifecycle.rs` |
| OPAQUE ALSA PCM SPECS (2026-08-21) [EXISTS — ALSA ARM ONLY] | [opaque-alsa-pcm-specs-2026-08-21.md](opaque-alsa-pcm-specs-2026-08-21.md) | `/proc/asound`, `CeraUI/AGENTS.md` |
| PIPEWIRE CAPTURE IS A CONFIGURATION, SO ITS TOKEN IS TOO (2026-08-28) [EXISTS] | [pipewire-capture-is-a-configuration-so-its-token-is-too-2026.md](pipewire-capture-is-a-configuration-so-its-token-is-too-2026.md) | `engine/tests/general.rs`, `sources/props.rs` |
| IDLE PREVIEW: POST-PROBE ERRORS + FRAMERATE-AWARE fMP4 FRAGMENTS (2026-07-30) [EXISTS] | [idle-preview-post-probe-errors-framerate-aware-fmp4-fragment.md](idle-preview-post-probe-errors-framerate-aware-fmp4-fragment.md) | `1e6 × den / num`, `engine/preview_publish.rs` |
| IDLE PREVIEW GEOMETRY (2026-07-31) [EXISTS] | [idle-preview-geometry-2026-07-31.md](idle-preview-geometry-2026-07-31.md) | `/var/lib/cerastream`, `engine/preview_leg/capture_geometry.rs` |
| PREVIEW ENCODE: RK3588 HARDWARE DEFAULT WITH IDLE LEASE (2026-09-04) [EXISTS] | [preview-encode-rk3588-hardware-default-with-idle-lease-2026.md](preview-encode-rk3588-hardware-default-with-idle-lease-2026.md) | ` / `, `cerastream-hal/tests/preview_selection_layout.rs`, `crates/cerastream-core/src/graph/properties.rs`, `crates/cerastream-hal/src/preview_capability.rs`, `docs/notes/dual-core-encode.md`, `docs/notes/hardware-preview-encode.md`, `docs/notes/hardware-validation.md`, `engine/preview_encode.rs` |
| HARDWARE-ENCODER PREFLIGHT (an encoder that segfaults must not take the engine, 2026-08-14) [EXISTS] | [hardware-encoder-preflight-an-encoder-that-segfaults-must-no.md](hardware-encoder-preflight-an-encoder-that-segfaults-must-no.md) | `crates/cerastream/src/engine/encoder_probe.rs`, `crates/cerastream/src/probe_encoder.rs`, `docs/notes/hardware-validation.md` |
| P0/P1 ARCHITECTURE-REVIEW FIXES (2026-08-28) [EXISTS] | [p0-p1-architecture-review-fixes-2026-08-28.md](p0-p1-architecture-review-fixes-2026-08-28.md) | `docs/notes/quality-findings.md` |
| RETIRED WITH THE ISLAND (2026-09) | [retired-with-the-island-2026-09.md](retired-with-the-island-2026-09.md) | Subsystem contract described in this section |
| THE COMPOSITOR'S OUTPUT IS PINNED (2026-09-19) [EXISTS — board-verified on a Rock 5B+] | [the-compositor-s-output-is-pinned-2026-09-19.md](the-compositor-s-output-is-pinned-2026-09-19.md) | `graph/properties.rs:70` |
| ANTI-PATTERNS | [anti-patterns.md](anti-patterns.md) | ` / `, ` feature: with the feature OFF (default dev/CI), `, ` for handshake/framing; `, `. H.265 egress stays on SRT/SRTLA (`, `.github/workflows/`, `/dev/videoN`, `32768x32768 @ 0/1`, `@ceraui/cerastream` |
| THE ENCODER RESTART COUNTERS ARE READ NOW (2026-09-19) [EXISTS — host-verified, NO board has run it] | [the-encoder-restart-counters-are-read-now-2026-09-19.md](the-encoder-restart-counters-are-read-now-2026-09-19.md) | ` / `, `docs/notes/encoder-restart-observability.md`, `engine/encoder_health.rs` |
| THE STOP TAIL: A TEARDOWN ENDS ON AN ACCESS-UNIT BOUNDARY (2026-09-19) [EXISTS — Rock 5B+ A/B] | [the-stop-tail-a-teardown-ends-on-an-access-unit-boundary-202.md](the-stop-tail-a-teardown-ends-on-an-access-unit-boundary-202.md) | ` / `, `.omo/evidence/stop-tail-20260919/REPORT.md`, `engine/teardown.rs`, `origin/main`, `srtcore/core.cpp::closeInternal` |
| ROBUSTNESS FIXES (2026-06-19) | [robustness-fixes-2026-06-19.md](robustness-fixes-2026-06-19.md) | ` / `, `crates/cerastream-transport/Cargo.toml`, `crates/cerastream-transport/src/rist.rs`, `crates/cerastream-transport/src/srt_transport.rs`, `crates/cerastream/src/engine.rs`, `docs/notes/egress-reconnect-recovery.md`, `engine/transport.rs::ReconnectArm::poll`, `robustness/c*` |
| THE SPOOL ENGAGES WHEN THE RING AGES OUT, NOT ONLY ON A SEND FAILURE (2026-09-20) [EXISTS — board-reproduced on an Orange Pi 5+, fix is host-verified] | [the-spool-engages-when-the-ring-ages-out-not-only-on-a-send.md](the-spool-engages-when-the-ring-ages-out-not-only-on-a-send.md) | Subsystem contract described in this section |
| EGRESS SPOOL RING (Tasks 29–32) [EXISTS] | [egress-spool-ring-tasks-2932.md](egress-spool-ring-tasks-2932.md) | `/data/ceralive/spool`, `@ceraui/cerastream`, `config/ini.rs`, `crates/cerastream-core/src/config/mod.rs`, `crates/cerastream/src/engine/pipeline.rs`, `crates/cerastream/src/spool/`, `image-building-pipeline/docs/partition-contract.md` |
| DOCS DISCIPLINE (Rule A) | [docs-discipline-rule-a.md](docs-discipline-rule-a.md) | ` supplies portable H.264/H.265 capture through canonical `, `docs/ARCHITECTURE.md`, `docs/notes/keyframe-routing.md`, `docs/notes/uvc-h264.md` |

## WHERE TO LOOK
Read the [contracts](#preserved-agent-contracts) and [picture, standby and preset rules](picture.md).

| Code path or task | Contract |
|---|---|
| Journal severity, baseline comparison and forced cuts [EXISTS] | [Journal severity](journal-severity.md) |
| Build and platform prerequisites | [BUILD](build.md) |
| Hardware identity detection [EXISTS] | [Identity detection](../adding-a-platform.md#identity-detection-exists) |
| Static HAL [PARTIAL] | [Delegated layers](../adding-a-platform.md#staged-layer-model) |
| Codecs [EXISTS] | `VideoCodec::info()` in `crates/cerastream-core/src/graph/codec.rs`; [IDR headers](../notes/keyframe-routing.md) |
| Preview splice scaler [EXISTS] | `PreviewEncoderSpec.scaler` via `engine/preview_encode.rs` to `PreviewLegSpec.scaler` |
| Release packaging [EXISTS] | [Target-suite .deb](the-release-deb-is-built-in-the-target-suite.md) |
| Live bitrate limits | [Feedback](../notes/transport-bitrate-feedback.md) |
| LOC thresholds | [Gate and legacy ceilings](pure-loc-gate-legacy-debt-register-todo-6.md) |
| Golden fixture byte renders | [Builder freeze contracts](pure-loc-gate-legacy-debt-register-todo-6.md) |
| CI caches | [Contract](ci-cache-contract.md) |
| Soaks | [PR vs release](soak-gating-pr-fast-vs-release-full.md) |
| Subsystem inventory | [WHERE TO LOOK](where-to-look.md) |
| V4L2 | [Startup and inventory](video-discovery.md), [MJPEG open](../SOURCES.md#mjpeg-camera-open) |
| Private plugin view and preview admission | [Service runtime](../systemd-interplay.md), [preview bounds](../PREVIEW.md) |
| Capabilities, Prepare fence, Start/Cancel | [Capability contract](capability-contract.md), [IPC schema](../adr/schema.md) |
| Program audio, live controls, levels and synthetic fixture admission | [PROGRAM AUDIO](audio-switching-phase-1-5.md) |
| PipeWire capture clock policy and bounded hand-over | [Isolated audio harness](../notes/audio-clock-characterization.md) |
| ALSA drift characterization and qualification limits | [ALSA clock notes](../notes/alsa-drift.md) |
| Selected kernel card without a PipeWire node [PARTIAL: host tests only] | [Card re-enumeration](../adr/ADR-0010-pipewire-capture.md); `engine/audio/preflight/reprobe.rs` |
| HDMI EDID transactions | [HDMI-RX EDID contract](hdmi-rx-edid-profiles-are-a-transaction-2026-09-05.md) |
| UVC | [Modes](deliverable-modes-uvc-cameras.md) |
| Passthrough | [Same codec](same-codec-passthrough-todo-16.md) |
| Adaptive RTT | [Parity](../../crates/cerastream-bitrate/README.md) |
| SRT | [Connect timeout](srt-connect-timeout-per-role-srto-conntimeo.md), [standby color and return](../notes/rtmp-srt-pull.md) |
| Watchdog eligibility during bounded reconnect [EXISTS] | [ADR-0005: supervision](../adr/ADR-0005-supervision.md) |
| Apply, manual picks, standby and Restore | [Failover rate policy](../notes/capture-leg-resilience.md#failover_rate_policy) |
| Stop during an SRT/SRTLA reconnect [EXISTS] | [Session retirement](../notes/session-retirement.md#retiring-during-reconnect) |
| Probe close, capture-leg degradation, recovery and live startup order | [Capture-leg bus errors](capture-leg-bus-errors-post-splice-degrade-2026-07-27.md) |
| Live switch-target mode metadata [EXISTS] | [Session switch targets](../notes/session-switch-targets.md) |
| RK3588 normalization [EXISTS] | [Island and picture fit](rk3588-capture-normalization-requires-the-island.md) |
| UHD ball | [Timing](../notes/synthetic-fallback-timing.md) |
| Composition graph [EXISTS] | [RK3588 session mode](rk3588-composition-is-a-distinct-session-mode.md) |
| Custom composition geometry at start and live [EXISTS; recorder only] | [Geometry contract](../notes/composition-geometry.md) |
| Composition primary loss | [Fault boundary](a-composition-primary-loss-is-one-fault-not-one-per-leg-2026.md) |
| Live capture loss / standby | [Transitions](capture-loss-never-stops-the-picture-standby-suspensions-int.md) |
| UVC selectors | [UVC DEVICE SELECTION (`libuvch264src` index, 2026-07-27) [EXISTS]](uvc-device-selection-libuvch264src-index-2026-07-27.md) |
| Held capture devices | [libuvc presence contract](libuvc-held-devices-the-engine-s-own-open-is-not-an-unplug-2.md) |
| Preview sizes and errors | [Canvas and MSE](../PREVIEW.md), [timing](idle-preview-post-probe-errors-framerate-aware-fmp4-fragment.md) |
| Shape and orientation | [Schema](../adr/schema.md#source-orientation), [idle](idle-preview-geometry-2026-07-31.md) |
| Audio-meter stuck release | [Quarantined, never abandoned [EXISTS]](a-stuck-sidecar-release-is-quarantined-never-abandoned-2026.md) |
| Cross-cutting safety and wire obligations | [ANTI-PATTERNS](anti-patterns.md) |
| Spool / backlog / live RAM sizing | [Ring sizing](../EGRESS.md#ram-catch-up-window), [EGRESS SPOOL RING (Tasks 29–32) [EXISTS]](egress-spool-ring-tasks-2932.md) |
| Documentation / canonical UVC naming | [DOCS DISCIPLINE (Rule A)](docs-discipline-rule-a.md) |

## Summary from the former README

Contributor contracts: [lean agent rules](../../AGENTS.md),
[engine subsystem index](README.md), and
[CeraUI TypeScript client](https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream).
The indexes preserve the detailed engineering obligations and qualification limits.
