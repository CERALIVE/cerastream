# cerastream — streaming engine

Parent: [Workspace rules](https://github.com/CERALIVE/ceralive/blob/master/AGENTS.md)

<!-- workspace-hard-rules:begin -->
## Workspace hard rules (identical in every CeraLive AGENTS.md)
- Commits and PRs carry the human author only: no Co-authored-by, no AI attribution.
- Start from the updated canonical branch; rebase to update; never `reset --hard` or discard others' work.
- One focused PR per repo, opened against CERALIVE/<repo>; the root policy PR merges first.
- A repo is self-contained: no path above its root; consume @ceralive packages from the registry, never link:/file:.
- Never delete, skip or weaken a test; every behavior change ships with a test.
- A user-visible change updates docs.ceralive.tv in English and Spanish (es-419), and any ceralive.tv claim it touches, in the same release.
- AGENTS.md holds rules and routing only, within budget; contracts and history live in docs/agents/.
- Full canon: https://github.com/CERALIVE/ceralive/blob/master/AGENTS.md
<!-- workspace-hard-rules:end -->

## ROLE
Typed capture graphs, encode, bonded egress, IPC, preview and audio meter.
Hardware evidence is tuple-specific.
Any accepted targeted Stop interrupts Start, Apply and layout writes. Only an
operator Stop interrupts camera work, including secondary preparation. A
quarantined outcome blocks all paths. See [IPC limits](docs/adr/schema.md).
Keep the [inset wait](docs/agents/rk3588-composition-is-a-distinct-session-mode.md)
interruptible and separate from recovery.
Preserve the [latest layout](docs/notes/capture-leg-resilience.md#composition-down-latch-then-suspend-then-resume)
through inset, encoder and rate changes and rollback. Require picture proof
before saving a replacement. Either layout camera beats a spare.
Save a proven layout cover separately from the wanted layout. Check explicit
format edits against the camera on air. Black is not a camera proof.
Keep the ordered pair across shared size edits. Auto resumes by physical
place. Picking the inset during suspension swaps roles; Switch cancels return.
Keep a lost inset rejoinable across Apply. Report it degraded, not the main camera absent.
Persist applied live controls for Apply, rollback and recovery, never
echoed requests or standby clamps.

## STRUCTURE
- `crates/` — engine, core, HAL, IPC, transport and shared types
- `crates/cerastream-ipc/tests/fixtures/ipc/` (IPC corpus)
- `ci/` — suite pins and cross-build tooling
- `packaging/` — device package contracts
- `scripts/` — ownership, LOC and template gates
- `tests/` — integration, boot and hardware drills
- `docs/` — ADRs, engineering notes and preserved contracts

## COMMANDS
[Gates, CI and soaks](docs/agents/commands.md).
Never let tests run real `sudo` or load/unload modules on a developer host.
Run the full gate in isolation: `sources_hotplug` tries `modprobe` directly,
then `sudo -n`. Keep the privileged loopback check in disposable CI.

## WHERE TO LOOK
Read the [contracts](docs/agents/README.md) and [first map, picture, standby and preset rules](docs/agents/picture.md)
before editing. While the switch is guarded, admit only frames stamped by the
selected camera open. Previously admitted
frames can finish but cannot prove a new choice. Never report an unconfirmed
picture change as applied or reverted. Keep any program that passes Apply's
live check available for rollback even before the first supervision tick.
Treat each camera loss through rollback confirmation as live loss, including
a backup lost at open. Keep every handoff inside the same rollback deadline.

See the [task map](docs/agents/README.md#where-to-look) for paths and limits.

- Build and release: [prerequisites](docs/agents/build.md), [target-suite packaging](docs/agents/the-release-deb-is-built-in-the-target-suite.md), [CI caches](docs/agents/ci-cache-contract.md), [soaks](docs/agents/soak-gating-pr-fast-vs-release-full.md).
- Review: [LOC and golden fixtures](docs/agents/pure-loc-gate-legacy-debt-register-todo-6.md), [journal severity and storage](docs/agents/journal-severity.md), [safety and wire rules](docs/agents/anti-patterns.md), [docs and UVC naming](docs/agents/docs-discipline-rule-a.md).
- Platform and capture: [identity and HAL](docs/adding-a-platform.md), [V4L2 inventory, Start wait and camera handoff](docs/agents/video-discovery.md), [camera open](docs/SOURCES.md), [UVC modes](docs/agents/deliverable-modes-uvc-cameras.md).
- [Camera modes](docs/notes/source-mode-ceiling.md): rates per size; lists differ from ranges. Reopen insets against resolved stream size.
- MJPEG capture and measurement use listed rates. H.26x uses plugin names or exact intervals.
- Start and live changes: [capabilities](docs/agents/capability-contract.md), [IPC](docs/adr/schema.md), [readiness retry, failover and recovery](docs/notes/capture-leg-resilience.md), [switch targets](docs/notes/session-switch-targets.md).
- [Test pictures](docs/notes/synthetic-fallback-timing.md#on-demand-test-pictures-exists-host-tests-only): `a` and `b` run only while picked; black always runs.
- Video: [which camera opened](docs/agents/picture.md), [RK3588 normalization](docs/agents/rk3588-capture-normalization-requires-the-island.md), [composition](docs/agents/rk3588-composition-is-a-distinct-session-mode.md), [geometry](docs/notes/composition-geometry.md), [keyframes](docs/notes/keyframe-routing.md).
- Preview: [plugin visibility](docs/systemd-interplay.md), [admission and errors](docs/PREVIEW.md), [camera presence during and after open](docs/PREVIEW.md#camera-presence-during-open), [idle geometry](docs/agents/idle-preview-geometry-2026-07-31.md).
- Audio: [mixing and controls](docs/agents/audio-switching-phase-1-5.md), [PipeWire](docs/adr/ADR-0010-pipewire-capture.md), [ALSA drift](docs/notes/alsa-drift.md).
- Transport: [bitrate](docs/notes/transport-bitrate-feedback.md), [spool](docs/EGRESS.md), [SRT and RTMP inputs](docs/notes/rtmp-srt-pull.md), [Stop during reconnect](docs/notes/session-retirement.md#retiring-during-reconnect).

## HARD RULES
- Journal payload bytes stay unchanged; compare storage with an unprefixed baseline. Only forced whitespace cuts and native omission of whole whitespace-only records are storage exceptions; see the journal contract above.
- cerastream is the SOLE engine; ceracoder is retired, never a fallback.
- UVC H.264/H.265 capture uses libuvcsrc (aliases retained); never substitute v4l2src after failure.
- Preview-error reasons must render honest CeraUI bands; rejected-limit is a ladder event, never endless Connecting.
- Keep no-source-applied, source-unavailable, source-orientation-unavailable, device-busy, pipeline-failed, passthrough-active and rejected-limit wire reasons.
- webrtcbin + libnice are image dependencies; the engine .deb is built with --features webrtc.
- Consumers import producer types and never shadow wire types; a CeraUI consumer of a new field merges only after the producer commit is on main.
- Keep IPC additive within its major; update Rust and schema.md together and regenerate fixtures, never hand-edit them; CeraUI mirrors the schemas in Zod.
- CeraUI owns its client in-repo (packages/cerastream); never reintroduce an npm bindings package.
- Bun: only the `ceraui-client-live` job uses Bun, at the exact version in the checked-out CeraUI `package.json` `packageManager` (CeraUI's own pin), because it installs and tests CeraUI's lockfile.
- No path above this checkout in tracked code, tests or docs; no sibling fixture symlinks.
- RK3588 uses our MPP/RGA island path; no software pixel or generic capture fallback.
- Live all-camera loss enters black standby with audio/egress alive; no bars, silent stop or supervisor restart to Idle.
- Keep lost cameras rejoinable; route live losses through `Session::plan_degrade` and keep them in `StreamCameras`.
- Only video rows can fill camera picks or enter camera recovery, even on a shared USB unit.
- When adapting, resolve the backup's own format. Keep the picked camera's settings for its return.
- After Switch, Apply must keep the working camera preset unless the operator changes it.
- Device IDs are persisted wire contracts; add aliases rather than rename. Resolve UVC selectors at every open.
- For a live return from an adapted backup, check the requested format as well as size and rate (`engine/small_backup.rs`).
- Set `alsasrc` devices through `graph::properties::set_alsa_device`. Keep [PCM references](docs/SOURCES.md) separate from PipeWire names. Preserve [spool privacy](docs/EGRESS.md) and [preview bounds](docs/PREVIEW.md).
- Missing capability/counter data means unknown, never zero or inferred support; hardware claims need real-board evidence.
- Preview WebRTC reuses the shared encode; host ICE only by default, no shipped STUN/TURN.
- Never gate program PLAYING on the [live preview's first frame](docs/PREVIEW.md).
- Before releasing idle preview, retain the selected camera's discovery row through Start. Verify the same attachment, never a twin reusing its node. Never open the camera or stream graph before preview's bounded NULL acknowledgement; timeout is `preview-encoder-busy`.
- Reader shutdown must not crash the engine. Use `rtmp2src`, never `rtmpsrc`; cancel redials before graph teardown.
- Quarantine unresolved GStreamer teardown; never abandon still-owned pipelines or race replacement ownership.
- Ordinary PipeWire [preflight](docs/agents/audio-switching-phase-1-5.md) waits for audio only to protect close. Require PLAYING and confirmed release, not delivery. Keep ALSA independent of buffer arrival.
- Only a live settings rollback may replace a failed single unbound PipeWire microphone open after preflight with silence. Require confirmed close and honor cancellation. Never extend this to automatic transitions.
- Admit live camera-swap steps separately; same-node inventory DV reads get bounded grace before NULL and never claim capture.
- No engine await in IPC inbound select!; no engine mutex held across bounded GStreamer probes.
- Release from canonical main SHA only; immutable tags, target-suite containers, suite-coupled plugin pin and both ELF GLIBC gates.
- No GStreamer srtsink, production gst_parse_launch or IPC internal crate deps; keep typed graph and transport boundaries.
