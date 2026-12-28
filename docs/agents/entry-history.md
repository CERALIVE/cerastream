# Former engine navigation

Superseded 2026-12-28. These sections record previous instructions, not current
policy. Use the [engine rules](../../AGENTS.md), [task map](README.md#where-to-look)
and [current test restrictions](commands.md). Hotplug requires an explicit
opt-in on disposable CI. Do not follow the old reading order below.

## COMMANDS
[Gates, CI and soaks](commands.md).
Never let tests run real `sudo` or load/unload modules on a developer host.
Run the full gate in isolation: `sources_hotplug` tries `modprobe` directly,
then `sudo -n`. Keep the privileged loopback check in disposable CI.

## WHERE TO LOOK
Read the [contracts](README.md) and [first map, picture, standby and preset rules](picture.md)
before editing. While the switch is guarded, admit only frames stamped by the
selected camera open. Previously admitted
frames can finish but cannot prove a new choice. Never report an unconfirmed
picture change as applied or reverted. Keep any program that passes Apply's
live check available for rollback even before the first supervision tick.
Treat each camera loss through rollback confirmation as live loss, including
a backup lost at open. Keep every handoff inside the same rollback deadline.

See the [task map](README.md#where-to-look) for paths and limits.

- Build and release: [prerequisites](build.md), [target-suite packaging](the-release-deb-is-built-in-the-target-suite.md), [CI caches](ci-cache-contract.md), [soaks](soak-gating-pr-fast-vs-release-full.md).
- Review: [LOC and golden fixtures](pure-loc-gate-legacy-debt-register-todo-6.md), [journal severity and storage](journal-severity.md), [safety and wire rules](anti-patterns.md), [docs and UVC naming](docs-discipline-rule-a.md).
- Platform and capture: [identity and HAL](../adding-a-platform.md), [V4L2 inventory, Start wait and camera handoff](video-discovery.md), [camera open](../SOURCES.md), [UVC modes](deliverable-modes-uvc-cameras.md).
- [Camera modes](../notes/source-mode-ceiling.md): rates per size; lists differ from ranges. Reopen insets against resolved stream size.
- MJPEG capture and measurement use listed rates. H.26x uses plugin names or exact intervals.
- Start and live changes: [capabilities](capability-contract.md), [IPC](../adr/schema.md), [readiness retry, failover and recovery](../notes/capture-leg-resilience.md), [switch targets](../notes/session-switch-targets.md).
- [Test pictures](../notes/synthetic-fallback-timing.md#on-demand-test-pictures-exists-host-tests-only): `a` and `b` run only while picked; black always runs.
- Video: [which camera opened](picture.md), [RK3588 normalization](rk3588-capture-normalization-requires-the-island.md), [composition](rk3588-composition-is-a-distinct-session-mode.md), [geometry](../notes/composition-geometry.md), [keyframes](../notes/keyframe-routing.md).
- Preview: [plugin visibility](../systemd-interplay.md), [admission and errors](../PREVIEW.md), [camera presence during and after open](../PREVIEW.md#camera-presence-during-open), [idle geometry](idle-preview-geometry-2026-07-31.md).
- Audio: [mixing and controls](audio-switching-phase-1-5.md), [PipeWire](../adr/ADR-0010-pipewire-capture.md), [ALSA drift](../notes/alsa-drift.md).
- Transport: [bitrate](../notes/transport-bitrate-feedback.md), [spool](../EGRESS.md), [SRT and RTMP inputs](../notes/rtmp-srt-pull.md), [Stop during reconnect](../notes/session-retirement.md#retiring-during-reconnect).
