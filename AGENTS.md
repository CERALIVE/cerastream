# cerastream

Parent: [`../AGENTS.md`](../AGENTS.md)

## ROLE IN THE GROUP

The sole streaming engine (Rust); it replaced the C `ceracoder`, fully retired 2026-06-11. Captures → encodes → ships
MPEG-TS over a bonded SRT path. Runs as `cerastream.service`; driven by CeraUI over a
JSON-RPC/UDS control plane. **Private repo** (`CERALIVE/cerastream`), canonical branch
`main`.

**Depends on (at maturity):** GStreamer 1.0 (`gstreamer-rs`), system/`CERALIVE` libsrt
(`pkg-config srt`, SONAME `libsrt.so.1.5`, hand-rolled `bindgen` FFI — ADR-0001),
`fallbackswitch` (gst-plugins-rs).
**Consumed by:** CeraUI backend via the npm package `@ceralive/cerastream` — **NOT** a
sibling `link:` (deliberate break from the ceracoder/srtla pattern; ARCHITECTURE §7).

> **Status:** first boot (Task 29). All six crates are filled in and wired: the
> `cerastream` bin now implements `cerastream-ipc::EngineControl` (`src/engine.rs`),
> composing the live program graph — `videotestsrc` legs → `fallbackswitch` →
> HAL-selected encoder → `mpegtsmux` → `appsink` → `dyn Transport` (libsrt FFI) — with
> the 20 ms bitrate loop and the JSON-RPC control plane. The end-to-end lifecycle test
> (`tests/e2e_stream.rs`) streams real SRT into `srt-live-transmit` for 60 s with a live
> bitrate change and an A→B input switch, then exits clean with an ffprobe-clean file; a
> companion crash-restart test (`tests/crash_restart.rs`) proves a `kill -9` stale socket
> is cleared on restart. Generic (x264enc) profile is the validated path; hardware
> encoders + real capture sources plug
> in behind the same HAL / `SwitchEngine` / `fallbackswitch` seams.

## STRUCTURE

```
cerastream/
├── Cargo.toml                       # workspace (CalVer in [workspace.package])
├── crates/
│   ├── cerastream-core/             # GStreamer graph + fallbackswitch + appsink
│   │   ├── src/sources/             # source-leg builders + GstDeviceMonitor hotplug registry
│   │   └── src/liveness.rs          # frame-production liveness (zombie-encode detector)
│   ├── cerastream-hal/              # match-only encoder select
│   ├── cerastream-transport/        # Transport trait + libsrt FFI + RTMP(S) egress (ADR-0001)
│   ├── cerastream-bitrate/          # 20 ms control loop (adaptive/AIMD/fixed)
│   ├── cerastream-ipc/              # JSON-RPC/NDJSON control plane (ADR-0002)
│   └── cerastream/                  # bin: wires crates → cerastream.service
│       ├── src/engine.rs            # EngineControl impl: live program graph + bitrate loop + events
│       ├── src/run.rs              # `run --config`: control plane + engine + shutdown ordering
│       └── src/{notify,watchdog,supervise}.rs  # sd_notify + watchdog gating + simulated run loop
├── packaging/                       # Debian .deb recipe (Task 37)
│   ├── systemd/cerastream.service   # Type=notify unit (WatchdogSec=90)
│   ├── postinst                     # fpm after-install: ceracoder.conf → cerastream.toml migration
│   └── README.md                    # recipe doc (payload, Depends, migration contract)
├── bindings/typescript/            # @ceralive/cerastream (Bun + Zod, npm-published)
├── docs/                            # ARCHITECTURE, CRATES, adr/, boot-parity, notes/
└── tests/
    ├── boot-parity.sh              # cutover gate: 6 systemd-driven checks (Task 36; generic PASS recorded)
    └── fixtures/pipelines/         # 126 READ-ONLY pipeline copies (ceracoder@67c80fe)
```

## BUILD

```bash
cargo build
cargo test                       # unit tests + fixture integrity guard
cargo clippy -- -D warnings
cargo fmt --check
cd bindings/typescript && bun install && bun test
```

The WebRTC remote-preview consumer (Task 30) is behind the non-default `webrtc`
feature, which adds the live `webrtcbin` media path (gst-plugins-bad). The signaling
state machine, session cap, STUN config, and ICE-failure path are pure and run under
the default features; build/lint the live consumer with the feature on:

```bash
cargo build -p cerastream-core --features webrtc
cargo clippy -p cerastream-core --features webrtc --all-targets -- -D warnings
cargo test  -p cerastream-core --features webrtc --test webrtc_live   # SKIPs if webrtcbin absent
```

## WHERE TO LOOK

| Task | Location |
|------|----------|
| Programmatic pipeline graph builder | `crates/cerastream-core/src/graph/` (`builder` → `GraphSpec` → `realize`) |
| Capture-source builders + hotplug device registry | `crates/cerastream-core/src/sources/` (`spec` builders · `registry` · `monitor`) |
| Input switching + failover state machine | `crates/cerastream-core/src/switching/` (`state` FSM · `engine` policy · `policy` · `graph` live `fallbackswitch`); spec = [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) §4 Diagram 3. Soak/failover evidence: `cargo run --example switch-soak [-- --failover]` |
| Graph equivalence vs the 126 golden fixtures | `crates/cerastream-core/tests/golden_fixtures.rs` + [`tests/fixtures/WAIVERS.md`](tests/fixtures/WAIVERS.md) |
| Audio codec support (v1) | [`docs/CRATES.md`](docs/CRATES.md) "Audio codec support (v1)" |
| Approved crate set / add-a-crate policy | [`docs/CRATES.md`](docs/CRATES.md) |
| Crate map, threading, data flow, transition | [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) |
| Transport boundary (FFI, `Transport` trait) | [`docs/adr/ADR-0001-transport-boundary.md`](docs/adr/ADR-0001-transport-boundary.md) |
| RTMP(S) egress (TS→FLV via `rtmp2sink`) | `crates/cerastream-transport/src/rtmp.rs` (`Rtmp`, `RtmpConfig`, `make_rtmp`); H.264+AAC only, no H.265-over-RTMP |
| GStreamer element availability gate (feeds Task 37 `.deb` Depends) | `crates/cerastream-transport/tests/check-gst-plugins.sh` (fail-closed on the required RTMP-egress chain) |
| aarch64 cross-compile (reproducible sysroot: gcc-aarch64 + GStreamer + libsrt) | `ci/cross/` (`Dockerfile.aarch64` · `build-cross.sh` · [`README.md`](ci/cross/README.md)); CI job `cross-aarch64` in `.github/workflows/ci.yml` |
| Per-platform hardware encoder validation (HAL property mapping + real encode) | [`docs/notes/hardware-validation.md`](docs/notes/hardware-validation.md) + `tests/hw-smoke.sh` (per-board: PASS / gated exit 77 / FAIL) |
| `fallbackswitch` / gst-plugins-rs packaging decision (the `.deb` consequence) | [`docs/notes/gst-plugins-packaging.md`](docs/notes/gst-plugins-packaging.md) |
| Debian `.deb` recipe (binary + bundled `fallbackswitch.so` + postinst migration) | `packaging/` + [`packaging/README.md`](packaging/README.md); CalVer build/publish in [`.github/workflows/publish-release.yml`](.github/workflows/publish-release.yml) |
| Control-IPC wire format | [`docs/adr/ADR-0002-control-ipc.md`](docs/adr/ADR-0002-control-ipc.md) |
| Control-IPC server (JSON-RPC/UDS, dispatch, event fan-out) | `crates/cerastream-ipc/src/` (`server` → `dispatch` → `EngineControl`; `bus` fans out events) |
| Engine seam the IPC server drives | `crates/cerastream-ipc/src/engine.rs` (`EngineControl` trait — the **bin** implements it in `crates/cerastream/src/engine.rs`, Task 29) |
| Engine assembly (`EngineControl` impl, live program graph, 20 ms bitrate loop, event publishing) | `crates/cerastream/src/engine.rs` |
| `run --config` lifecycle (control plane + engine + shutdown ordering) + e2e/crash-restart tests | `crates/cerastream/src/run.rs`; `crates/cerastream/tests/{e2e_stream,crash_restart}.rs` |
| Cross-language IPC conformance fixtures | `crates/cerastream-ipc/tests/conformance.rs` emits → `bindings/typescript/fixtures/ipc/` ← `tests/ipc-conformance.test.ts` parses |
| v1 IPC message inventory (Zod) | [`docs/adr/schema.md`](docs/adr/schema.md) |
| Cutover gate | [`docs/boot-parity-gate.md`](docs/boot-parity-gate.md) + [`tests/boot-parity.sh`](tests/boot-parity.sh) |
| Public IPC contract package | `bindings/typescript/` |
| Golden fixtures (read-only) | `tests/fixtures/pipelines/` |
| Process supervision (sd_notify READY/WATCHDOG/STOPPING, run loop) | `crates/cerastream/src/{notify,watchdog,supervise}.rs` + `packaging/systemd/cerastream.service` |
| Frame liveness / zombie-encode detector | `crates/cerastream-core/src/liveness.rs` (port of `ceracoder/src/gst/frame_liveness.c`) |
| On-demand local preview (WebCodecs WS leg + audio levels) | `crates/cerastream-core/src/preview/` (`leg`/`server`/`framing`/`levels`, Task 27, ADR-0002 §5) |
| WebRTC remote preview (attach-on-demand: signaling FSM, session cap, STUN, ICE failure, `webrtcbin` consumer) | `crates/cerastream-core/src/preview/webrtc/` (`signaling` FSM · `session` cap/lifecycle · `ice` STUN + gated `webrtcbin` consumer; `mod.rs` re-exports the surface) (Task 30, ADR-0002 §5 remote tier); engine wiring in `crates/cerastream/src/engine.rs` (`preview_session` / `sweep_preview_timeouts`); decision note [`docs/notes/webrtc-remote-preview.md`](docs/notes/webrtc-remote-preview.md) |
| Capture-source decisions (Cam Link 4K, UVC/DJI H.264) | [`docs/notes/camlink.md`](docs/notes/camlink.md), [`docs/notes/uvc-h264.md`](docs/notes/uvc-h264.md) |

## ANTI-PATTERNS

- **No 7th crate without written justification** in the PR description (six is the
  ceiling — see `docs/CRATES.md`). Update `docs/CRATES.md` + `docs/ARCHITECTURE.md` §1
  if the set ever changes.
- **No GStreamer `srtsink`** — egress is `appsink → libsrt FFI` only (ADR-0001 §a).
- **No H.265-over-RTMP and no Rust RTMP stack** — RTMP egress carries FLV (H.264 + AAC
  only) and uses the gst-plugins-bad `rtmp2sink` for handshake/framing; `Rtmp` just feeds
  the `appsrc`. H.265 egress stays on SRT/SRTLA (`crates/cerastream-transport/src/rtmp.rs`).
- **No `gst_parse_launch` in production graphs** — `cerastream-core::graph` builds
  pipelines element-by-element from a typed `GraphSpec`. The only launch-string parser
  is the test-only oracle in `tests/launch/`. Reach load-bearing elements by `Role`
  (typed handles), never by the ceracoder magic element names.
- **No dynamic plugin loading in HAL** — trait objects + `match` only (learnings.md).
- **`SrtlaFeed` stays a named variant**; **`Rist` stays uninhabited** until the
  `rist-support` openspec change (ADR-0001 Oracle cautions).
- **No second preview encode for WebRTC** — the remote tier taps Task 27's shared
  H.264 access-unit stream (`appsrc → rtph264pay → webrtcbin`); it must never add a
  second encoder. **No TURN in v1** — the remote tier is STUN-only (default public
  STUN); a TURN field is deliberately absent (`docs/notes/webrtc-remote-preview.md`).
  The `webrtcbin` element is a runtime gst-plugins-bad dependency: the live path is
  behind the `webrtc` feature and skips when the element is absent.
- **Don't edit `tests/fixtures/pipelines/`** — they are read-only copies of ceracoder.
  Any refresh re-copies from a named SHA + regenerates `fixtures.sha256`.
- **Don't symlink fixtures** to `ceracoder/` — copies only (Rule D: the repo builds
  standalone in CI with no sibling checkout).
- **Don't wire `@ceralive/cerastream` as a sibling `link:`** in CeraUI — it is a
  published npm package by design (ARCHITECTURE §7).
- **No path above the repo root** in any tracked file; the local orchestration
  scratch dir is gitignored and must appear in no other tracked file (Rule D).
- **Don't hand-bump per-crate versions** — they share the workspace CalVer version.
- **Don't add an internal dep to `cerastream-ipc`** — it is the standalone public-
  contract crate. The engine adapter (the `cerastream` **bin**) implements
  `cerastream-ipc::EngineControl`; the edge points bin → ipc. It lives in the bin, not
  `cerastream-core`, because the impl wires `cerastream-hal`/`cerastream-transport`,
  which depend on core — a core-side impl would be a dependency cycle (ADR-0002 sanctions
  a bin-side adapter). Adding `ipc → core` is still forbidden; keep business logic behind
  the trait, never in the IPC crate (dispatch only).
- **Don't hand-edit `bindings/typescript/fixtures/ipc/`** — they are generated by
  `crates/cerastream-ipc/tests/conformance.rs` (deterministic). Change a message
  shape in `messages.rs`/`events.rs` + `schema.md` + the Zod schema together, then
  re-run `cargo test -p cerastream-ipc` to regenerate.
- **Don't revert the aarch64 cross job to a bare `cargo check --target`** — the
  GStreamer/libsrt FFI means it now needs the `ci/cross/` arm64 sysroot (pkg-config
  cross + bindgen target). A plain `--target` build fails at pkg-config cross-probe.
- **Don't pass QEMU off as hardware validation** — the emulated boot smoke proves
  the aarch64 ELF *starts*, nothing more. Hardware encoders (`nvv4l2*`/`mpp*`/`qsv*`)
  are validated ONLY on the real board (`tests/hw-smoke.sh`,
  `docs/notes/hardware-validation.md`); never promote a gated HAL claim to validated.

## DOCS DISCIPLINE (Rule A)

Any behavior/structure change updates this `AGENTS.md`, the `README.md`, and the
affected `docs/` files in the SAME PR. The ADRs and `docs/ARCHITECTURE.md` are the
canonical decision record — keep them current.
