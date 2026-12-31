# cerastream: streaming engine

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

Start with [local setup](README.md#build-and-test) or the [task map](docs/agents/README.md#where-to-look).

For crate ownership, use the [code map](README.md#code-and-control).

## ROLE
Typed capture graphs, encode, bonded egress, IPC, preview and audio meter.
Hardware evidence is tuple-specific.
Keep removed-device holds separate from [session retirement](docs/notes/session-retirement.md).
Any accepted targeted Stop interrupts Start, Apply and layout writes. Only an
operator Stop interrupts camera work, including secondary preparation. A
quarantined outcome blocks all paths. See [IPC limits](docs/adr/schema.md).
Keep the [inset wait](docs/agents/rk3588-composition-is-a-distinct-session-mode.md)
interruptible and separate from recovery.
Preserve the [latest layout](docs/notes/capture-leg-resilience.md#composition-down-latch-then-suspend-then-resume)
through inset, encoder and rate edits and rollback. Keep order on resize.
Require fresh proof per cut. Either eligible member beats a spare after dwell.
Main alone never proves both. Separate proof from intent. Stop and black
prove nothing. Check formats on air even after layout removal, not on idle spares.
Prove passthrough; time each USB attachment. Auto tracks place. Picking the
inset while suspended swaps roles on Apply or Switch. Keep a lost inset
rejoinable on Apply. Report it degraded, not main absent.
Persist applied live controls for Apply, rollback and recovery, never
echoed requests or standby clamps.

## STRUCTURE
- `crates/`: engine, core, HAL, IPC, transport and shared types
- `crates/cerastream-ipc/tests/fixtures/ipc/` (IPC corpus)
- `ci/`: suite pins and cross-build tooling
- `packaging/`: device package contracts
- `scripts/`: ownership, LOC and template gates
- `tests/`: integration, boot and hardware drills
- `docs/`: ADRs, engineering notes and preserved contracts

## COMMANDS
Keep full gates in isolated CI.
Never let tests run real `sudo` or load/unload modules on a developer host.
Only disposable CI may opt `sources_hotplug` into `modprobe` and `sudo -n`.

## WHERE TO LOOK
Before editing, read [picture rules](docs/agents/picture.md) and your task's
full contract from the [task map](docs/agents/README.md#where-to-look).
While the switch is guarded, admit only frames stamped by the
selected camera open. Previously admitted
frames can finish but cannot prove a new choice. Never report an unconfirmed
picture change as applied or reverted. Keep any program that passes Apply's
live check available for rollback even before the first supervision tick.
Treat each camera loss through rollback confirmation as live loss, including
a backup lost at open. Keep every handoff inside the same rollback deadline.

- [Build](docs/agents/build.md), [checks](docs/agents/commands.md), [journal contract](docs/agents/journal-severity.md).
- [Camera open](docs/SOURCES.md), [live loss and recovery](docs/notes/capture-leg-resilience.md#9-standby--the-last-camera-never-stops-the-picture).
- [Camera timing](docs/notes/capture-leg-resilience.md#same-rate-camera-timing), [switch targets](docs/notes/session-switch-targets.md).
- [Camera modes](docs/notes/source-mode-ceiling.md): rates per size; lists differ from ranges. Reopen insets against resolved stream size.
- MJPEG capture and measurement use listed rates. H.26x uses plugin names or exact intervals.
- [Capabilities](docs/agents/capability-contract.md), [Start and Cancel](docs/adr/schema.md#0250--attempt-scoped-start-and-cancel), [private client](README.md#control-ipc).
- [Test pictures](docs/notes/synthetic-fallback-timing.md#on-demand-test-pictures-exists-host-tests-only): `a` and `b` run only while picked; black always runs.
- Transport: [bitrate](docs/notes/transport-bitrate-feedback.md), [spool](docs/EGRESS.md), [SRT and RTMP inputs](docs/notes/rtmp-srt-pull.md), [Stop during reconnect](docs/notes/session-retirement.md#retiring-during-reconnect), [operator Stop tail](docs/agents/the-stop-tail-a-teardown-ends-on-an-access-unit-boundary-202.md).
- [Rule A](docs/agents/docs-discipline-rule-a.md): update affected authoritative docs in the same PR for every behavior or structure change. Review both entries; edit only affected claims, routes or instructions.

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
- Bun: only the `ceraui-client-live` job uses Bun, at the exact version in the checked-out CeraUI `package.json` `packageManager`, because it installs and tests CeraUI's lockfile.
- No path above this checkout in tracked code, tests or docs; no sibling fixture symlinks.
- RK3588 uses our MPP/RGA island path; no software pixel or generic capture fallback.
- Keep [program time and counters](docs/EGRESS.md#retained-connection) across retained graph changes. Preserve real gaps.
- Live all-camera loss enters black standby with audio/egress alive; no bars, silent stop or supervisor restart to Idle.
- Keep lost cameras rejoinable; route live losses through `Session::plan_degrade` and keep them in `StreamCameras`.
- Only video rows can fill camera picks or enter camera recovery, even on a shared USB unit.
- When adapting, resolve the backup's own format. Keep the picked camera's settings for its return.
- With `live-program-output`, keep the serving camera after Switch unless explicitly repicked.
- Device IDs are persisted wire contracts; add aliases rather than rename. Resolve UVC selectors at every open.
- Never invent capture modes for output edits or relax passthrough or fresh Start checks.
- Set `alsasrc` devices through `graph::properties::set_alsa_device`. Keep [PCM references](docs/SOURCES.md) separate from PipeWire names. Preserve [spool privacy](docs/EGRESS.md) and [preview bounds](docs/PREVIEW.md).
- Missing capability/counter data means unknown, never zero or inferred support; hardware claims need real-board evidence.
- Preview WebRTC reuses the shared encode; host ICE only by default, no shipped STUN/TURN.
- Never gate program PLAYING on the [live preview's first frame](docs/PREVIEW.md).
- Before releasing idle preview, retain the selected camera's discovery row through Start. Verify the same attachment, never a twin reusing its node. Never open the camera or stream graph before preview's bounded NULL acknowledgement; timeout is `preview-encoder-busy`.
- Reader shutdown must not crash the engine. Use `rtmp2src`, never `rtmpsrc`; cancel redials before graph teardown.
- Quarantine unresolved GStreamer teardown; never abandon still-owned pipelines or race replacement ownership.
- [Preflight](docs/agents/audio-switching-phase-1-5.md) requires PLAYING and confirmed release. Only PipeWire waits for audio to protect close. Bound monitor replacement.
- Only a live settings rollback may replace a failed single unbound PipeWire microphone open after preflight with silence. Require confirmed close and honor cancellation. Never extend this to automatic transitions.
- Admit live camera-swap steps separately; same-node inventory DV reads get bounded grace before NULL and never claim capture.
- No engine await in IPC inbound select!; no engine mutex held across bounded GStreamer probes.
- Release from canonical main SHA only; immutable tags, target-suite containers, suite-coupled plugin pin and both ELF GLIBC gates.
- No GStreamer srtsink, production gst_parse_launch or IPC internal crate deps; keep typed graph and transport boundaries.
