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
The sole CeraLive streaming engine: typed capture graphs, encode, bonded egress,
control IPC, local preview and audio meter. Hardware receipts remain tuple-specific.
Targeted operator Stop cuts into Apply and capture rebuilds; protocol and native
release limits are in [the IPC schema](docs/adr/schema.md).

## STRUCTURE
- `crates/` — engine, core, HAL, IPC, transport and shared types
- `bindings/` — public TypeScript IPC package
- `ci/` — suite pins and cross-build tooling
- `packaging/` — device package contracts
- `scripts/` — ownership, LOC and template gates
- `tests/` — integration, boot and hardware drills
- `docs/` — ADRs, engineering notes and preserved contracts

## COMMANDS
CI definition: `.github/workflows/ci.yml` (read all jobs for platform prerequisites).
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --all --profile ci
cargo test --all # documented fallback when nextest is unavailable
cargo test --doc --all
cargo test -p cerastream-ipc
cargo clippy -p cerastream-core --features webrtc --all-targets -- -D warnings
# WebRTC Nextest: .github/workflows/ci.yml, rust job, "webrtc feature (clippy + real-webrtcbin tests)".
python3 -m unittest discover -s scripts/tests -v
python3 scripts/check_loc.py check-register --base origin/main
python3 scripts/check_loc.py gate --base origin/main
cargo build -p cerastream-ipc --example ipc-echo-server
# in bindings/typescript:
bun install --frozen-lockfile
bun run lint
bun run typecheck
bun test
bun run build
```
Use `CERASTREAM_E2E_SECS=5` for PR-fast soaks; unset it for release-full.

## WHERE TO LOOK
Before changing anything else here, open [docs/agents/README.md](docs/agents/README.md)
and read the contract for the subsystem you touch. This index routes every preserved obligation.

| Code path or task | Contract |
|---|---|
| Journal severity, baseline comparison and forced cuts [EXISTS] | [Journal severity](docs/agents/journal-severity.md) |
| Build and platform prerequisites | [BUILD](docs/agents/build.md) |
| Hardware identity detection [EXISTS] | [Identity detection](docs/adding-a-platform.md#identity-detection-exists) |
| Static HAL layer model [PARTIAL; profiles, assembly slots, probe policy, bitrate properties and pixel-path reports delegate] | [Staged layer model](docs/adding-a-platform.md#staged-layer-model) |
| Codec parser, media type and wire identity [EXISTS] | `crates/cerastream-core/src/graph/codec.rs`; use `VideoCodec::info()` for codec mappings |
| Preview splice scaler [EXISTS] | HAL `PreviewEncoderSpec.scaler` flows through `engine/preview_encode.rs` to core `PreviewLegSpec.scaler` |
| Release packaging / suite | [THE RELEASE `.deb` IS BUILT IN THE TARGET SUITE [EXISTS]](docs/agents/the-release-deb-is-built-in-the-target-suite.md) |
| LOC thresholds / legacy ceilings | [PURE-LOC GATE + LEGACY DEBT REGISTER (Todo 6)](docs/agents/pure-loc-gate-legacy-debt-register-todo-6.md) |
| Golden fixture byte renders | [Builder freeze contracts](docs/agents/pure-loc-gate-legacy-debt-register-todo-6.md) |
| CI cache contracts | [CI CACHE CONTRACT](docs/agents/ci-cache-contract.md) |
| Soak timing | [SOAK GATING (PR-fast vs release-full)](docs/agents/soak-gating-pr-fast-vs-release-full.md) |
| Subsystem inventory | [WHERE TO LOOK](docs/agents/where-to-look.md) |
| Wire capabilities and scoped Start/Cancel | [Capability contract](docs/agents/capability-contract.md), [IPC schema](docs/adr/schema.md) |
| Program audio, live controls, levels and synthetic fixture admission | [PROGRAM AUDIO](docs/agents/audio-switching-phase-1-5.md) |
| PipeWire capture clock policy and bounded hand-over | [Isolated audio harness](docs/notes/audio-clock-characterization.md) |
| ALSA drift characterization and qualification limits | [ALSA clock notes](docs/notes/alsa-drift.md) |
| Selected kernel card without a PipeWire node [PARTIAL: host tests only] | [Card re-enumeration](docs/adr/ADR-0010-pipewire-capture.md); `engine/audio/preflight/reprobe.rs` |
| HDMI EDID transactions | [HDMI-RX EDID PROFILES ARE A TRANSACTION (2026-09-05) [EXISTS — code only, unrun on a board]](docs/agents/hdmi-rx-edid-profiles-are-a-transaction-2026-09-05.md) |
| UVC deliverable modes | [DELIVERABLE MODES (UVC cameras)](docs/agents/deliverable-modes-uvc-cameras.md) |
| Passthrough | [SAME-CODEC PASSTHROUGH (Todo 16) [EXISTS]](docs/agents/same-codec-passthrough-todo-16.md) |
| SRT connection budget | [SRT CONNECT TIMEOUT (per-role `SRTO_CONNTIMEO`) [EXISTS]](docs/agents/srt-connect-timeout-per-role-srto-conntimeo.md) |
| Watchdog eligibility during bounded reconnect [EXISTS] | [ADR-0005: supervision](docs/adr/ADR-0005-supervision.md) |
| Stop during an SRT/SRTLA reconnect [EXISTS] | [Session retirement](docs/notes/session-retirement.md#retiring-during-reconnect) |
| Capture-leg degradation / recovery / live startup order | [CAPTURE-LEG BUS ERRORS (post-splice degrade, 2026-07-27) [EXISTS]](docs/agents/capture-leg-bus-errors-post-splice-degrade-2026-07-27.md) |
| RK3588 normalization | [RK3588 CAPTURE NORMALIZATION REQUIRES THE ISLAND [EXISTS]](docs/agents/rk3588-capture-normalization-requires-the-island.md) |
| Composition graph | [RK3588 COMPOSITION IS A DISTINCT SESSION MODE [EXISTS]](docs/agents/rk3588-composition-is-a-distinct-session-mode.md) |
| Custom composition geometry at start and live [EXISTS; recorder only] | [Geometry contract](docs/notes/composition-geometry.md) |
| Composition primary loss | [A COMPOSITION PRIMARY LOSS IS ONE FAULT, NOT ONE PER LEG (2026-09-19) [EXISTS — host-verified, physical cable test still owed]](docs/agents/a-composition-primary-loss-is-one-fault-not-one-per-leg-2026.md) |
| Live capture loss / standby | [CAPTURE LOSS NEVER STOPS THE PICTURE: STANDBY, SUSPENSIONS, INTERNAL TRANSITIONS [EXISTS — host-verified; board rows per todo 17, all 16 OWED, no board access this execution]](docs/agents/capture-loss-never-stops-the-picture-standby-suspensions-int.md) |
| UVC selectors | [UVC DEVICE SELECTION (`libuvch264src` index, 2026-07-27) [EXISTS]](docs/agents/uvc-device-selection-libuvch264src-index-2026-07-27.md) |
| Held capture devices | [LIBUVC-HELD DEVICES (the engine's own open is not an unplug, 2026-07-27) [EXISTS]](docs/agents/libuvc-held-devices-the-engine-s-own-open-is-not-an-unplug-2.md) |
| Preview errors / timeline | [Idle errors, WebRTC liveness, fMP4 [EXISTS]](docs/agents/idle-preview-post-probe-errors-framerate-aware-fmp4-fragment.md) |
| Preview geometry | [IDLE PREVIEW GEOMETRY (2026-07-31) [EXISTS]](docs/agents/idle-preview-geometry-2026-07-31.md) |
| Audio-meter stuck release | [A STUCK SIDECAR RELEASE IS QUARANTINED, NEVER ABANDONED (2026-09-21) [EXISTS]](docs/agents/a-stuck-sidecar-release-is-quarantined-never-abandoned-2026.md) |
| Cross-cutting safety and wire obligations | [ANTI-PATTERNS](docs/agents/anti-patterns.md) |
| Spool / backlog | [EGRESS SPOOL RING (Tasks 29–32) [EXISTS]](docs/agents/egress-spool-ring-tasks-2932.md) |
| Documentation / canonical UVC naming | [DOCS DISCIPLINE (Rule A)](docs/agents/docs-discipline-rule-a.md) |

## HARD RULES
- Journal payload bytes stay unchanged; compare storage with an unprefixed baseline. Only forced whitespace cuts and native omission of whole whitespace-only records are storage exceptions; see the journal contract above.
- cerastream is the SOLE engine; ceracoder is retired, never a fallback.
- UVC H.264/H.265 capture uses libuvcsrc (aliases retained); never substitute v4l2src after failure.
- Preview-error reasons must render honest CeraUI bands; rejected-limit is a ladder event, never endless Connecting.
- Keep no-source-applied, source-unavailable, device-busy, pipeline-failed, passthrough-active and rejected-limit wire reasons.
- webrtcbin + libnice are image dependencies; the engine .deb is built with --features webrtc.
- Publish bindings before consumers use changed fields; consumers import producer types, never shadow wire types.
- Keep IPC additive within its major; update Rust, schema.md and Zod together; regenerate fixtures, never hand-edit them.
- CeraUI consumes public npm bindings, never sibling link: or file: dependencies.
- No path above this checkout in tracked code, tests or docs; no sibling fixture symlinks.
- RK3588 uses our MPP/RGA island path; no software pixel or generic capture fallback.
- Live all-camera loss enters black standby with audio/egress alive; no bars, silent stop or supervisor restart to Idle.
- Keep lost cameras rejoinable; degrade through Session::degrade_capture_leg and retain degraded_inputs.
- Device IDs are persisted wire contracts; add aliases rather than rename. Resolve UVC selectors at every open.
- Missing capability/counter data means unknown, never zero or inferred support; hardware claims need real-board evidence.
- Preview WebRTC reuses the shared encode; host ICE only by default, no shipped STUN/TURN.
- Never open a stream graph before idle preview's bounded NULL acknowledgement; timeout is preview-encoder-busy.
- Quarantine unresolved GStreamer teardown; never abandon still-owned pipelines or race replacement ownership.
- No engine await in IPC inbound select!; no engine mutex held across bounded GStreamer probes.
- Release from canonical main SHA only; immutable tags, target-suite containers, suite-coupled plugin pin and both ELF GLIBC gates.
- No GStreamer srtsink, production gst_parse_launch or IPC internal crate deps; keep typed graph and transport boundaries.
