# cerastream

Parent: [`../AGENTS.md`](../AGENTS.md)

## ROLE IN THE GROUP

The Rust streaming engine replacing the C `ceracoder`. Captures → encodes → ships
MPEG-TS over a bonded SRT path. Runs as `cerastream.service`; driven by CeraUI over a
JSON-RPC/UDS control plane. **Private repo** (`CERALIVE/cerastream`), canonical branch
`main`.

**Depends on (at maturity):** GStreamer 1.0 (`gstreamer-rs`), system/`CERALIVE` libsrt
(`pkg-config srt`, SONAME `libsrt.so.1.5`, hand-rolled `bindgen` FFI — ADR-0001),
`fallbackswitch` (gst-plugins-rs).
**Consumed by:** CeraUI backend via the npm package `@ceralive/cerastream` — **NOT** a
sibling `link:` (deliberate break from the ceracoder/srtla pattern; ARCHITECTURE §7).

> **Status:** engine crates landing wave-by-wave (core graph builder, hal profiles,
> bitrate balancers, and now **`cerastream-transport`** are implemented).
> `cerastream-transport` (Task 24): the `Transport` trait + hand-rolled `bindgen`
> libsrt FFI (`SrtTransport` for the `SrtDirect`/`SrtlaFeed` roles), the in-process
> reconnect state machine (ported from `ceracoder` `srt_reconnect.c`), the `Rtmp`
> stub, and the uninhabited `Rist` seam. `cerastream-ipc` and the `cerastream` bin
> wiring remain scaffold.

## STRUCTURE

```
cerastream/
├── Cargo.toml                       # workspace (CalVer in [workspace.package])
├── crates/
│   ├── cerastream-core/             # GStreamer graph + fallbackswitch + appsink
│   ├── cerastream-hal/              # match-only encoder select + GstDeviceMonitor
│   ├── cerastream-transport/        # Transport trait + libsrt FFI (ADR-0001)
│   ├── cerastream-bitrate/          # 20 ms control loop (adaptive/AIMD/fixed)
│   ├── cerastream-ipc/              # JSON-RPC/NDJSON control plane (ADR-0002)
│   └── cerastream/                  # bin: wires crates → cerastream.service
│       └── tests/fixtures_guard.rs  # golden-fixture integrity guard
├── bindings/typescript/            # @ceralive/cerastream (Bun + Zod, npm-published)
├── docs/                            # ARCHITECTURE, CRATES, adr/, boot-parity, notes/
└── tests/
    ├── boot-parity.sh              # cutover gate (fail-closed skeleton; Task 36 fills it)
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

## WHERE TO LOOK

| Task | Location |
|------|----------|
| Programmatic pipeline graph builder | `crates/cerastream-core/src/graph/` (`builder` → `GraphSpec` → `realize`) |
| Graph equivalence vs the 126 golden fixtures | `crates/cerastream-core/tests/golden_fixtures.rs` + [`tests/fixtures/WAIVERS.md`](tests/fixtures/WAIVERS.md) |
| Audio codec support (v1) | [`docs/CRATES.md`](docs/CRATES.md) "Audio codec support (v1)" |
| Approved crate set / add-a-crate policy | [`docs/CRATES.md`](docs/CRATES.md) |
| Crate map, threading, data flow, transition | [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) |
| Transport boundary (FFI, `Transport` trait) | [`docs/adr/ADR-0001-transport-boundary.md`](docs/adr/ADR-0001-transport-boundary.md) |
| Transport impl (SRT egress, libsrt FFI, reconnect, RIST seam) | `crates/cerastream-transport/` → [`README.md`](crates/cerastream-transport/README.md) |
| Control-IPC wire format | [`docs/adr/ADR-0002-control-ipc.md`](docs/adr/ADR-0002-control-ipc.md) |
| v1 IPC message inventory (Zod) | [`docs/adr/schema.md`](docs/adr/schema.md) |
| Cutover gate | [`docs/boot-parity-gate.md`](docs/boot-parity-gate.md) + [`tests/boot-parity.sh`](tests/boot-parity.sh) |
| Public IPC contract package | `bindings/typescript/` |
| Golden fixtures (read-only) | `tests/fixtures/pipelines/` |

## ANTI-PATTERNS

- **No 7th crate without written justification** in the PR description (six is the
  ceiling — see `docs/CRATES.md`). Update `docs/CRATES.md` + `docs/ARCHITECTURE.md` §1
  if the set ever changes.
- **No GStreamer `srtsink`** — egress is `appsink → libsrt FFI` only (ADR-0001 §a).
- **No `gst_parse_launch` in production graphs** — `cerastream-core::graph` builds
  pipelines element-by-element from a typed `GraphSpec`. The only launch-string parser
  is the test-only oracle in `tests/launch/`. Reach load-bearing elements by `Role`
  (typed handles), never by the ceracoder magic element names.
- **No dynamic plugin loading in HAL** — trait objects + `match` only (learnings.md).
- **`SrtlaFeed` stays a named variant**; **`Rist` stays uninhabited** until the
  `rist-support` openspec change (ADR-0001 Oracle cautions).
- **Don't edit `tests/fixtures/pipelines/`** — they are read-only copies of ceracoder.
  Any refresh re-copies from a named SHA + regenerates `fixtures.sha256`.
- **Don't symlink fixtures** to `ceracoder/` — copies only (Rule D: the repo builds
  standalone in CI with no sibling checkout).
- **Don't wire `@ceralive/cerastream` as a sibling `link:`** in CeraUI — it is a
  published npm package by design (ARCHITECTURE §7).
- **No path above the repo root** in any tracked file; the local orchestration
  scratch dir is gitignored and must appear in no other tracked file (Rule D).
- **Don't hand-bump per-crate versions** — they share the workspace CalVer version.

## DOCS DISCIPLINE (Rule A)

Any behavior/structure change updates this `AGENTS.md`, the `README.md`, and the
affected `docs/` files in the SAME PR. The ADRs and `docs/ARCHITECTURE.md` are the
canonical decision record — keep them current.
