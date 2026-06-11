# cerastream

The Rust streaming engine that replaces the C `ceracoder`. It captures video,
encodes it, and ships an MPEG-TS stream off the device over a bonded SRT path. It
runs as a long-lived `systemd` service (`cerastream.service`) and is driven by
CeraUI's backend over a structured JSON-RPC control plane.

> **Status:** scaffold (Wave 3, Task 16). The crates are empty-but-compiling with
> placeholder tests; engine features land in later waves. Architecture and the two
> load-bearing decisions are already settled — see the docs below.

## Workspace

Six crates (the approved set — see [`docs/CRATES.md`](docs/CRATES.md)):

| Crate | Kind | Responsibility |
|-------|------|----------------|
| `cerastream-core` | lib | Programmatic GStreamer graph + `fallbackswitch` input switcher + appsink callback |
| `cerastream-hal` | lib | `match`-only encoder selection + `GstDeviceMonitor` discovery (no dynamic plugin loading) |
| `cerastream-transport` | lib | `Transport` trait + libsrt FFI (ADR-0001) |
| `cerastream-bitrate` | lib | 20 ms bitrate-control loop (adaptive / AIMD / fixed) |
| `cerastream-ipc` | lib | JSON-RPC 2.0 / NDJSON control plane + preview socket (ADR-0002) |
| `cerastream` | bin | Entry point: wires the crates, runs `cerastream.service` |

## Build & test

```bash
cargo build              # build the whole workspace
cargo test               # unit tests + the golden-fixture integrity guard
cargo clippy -- -D warnings
cargo fmt --check
```

The TypeScript bindings (`@ceralive/cerastream`, the public IPC contract) build and
test with Bun:

```bash
cd bindings/typescript
bun install
bun test
```

## Versioning

CalVer (`YYYY.MINOR.PATCH`), mirroring the CeraUI Debian package convention
([`CeraUI/docs/APT_VERSION_CONTROL.md`](../CeraUI/docs/APT_VERSION_CONTROL.md)). All
workspace crates share one version in `[workspace.package]`; the npm bindings package
tracks the IPC schema version separately (ADR-0002 §4).

## License

Proprietary — this is a **private** repository (`CERALIVE/cerastream`).
`license = "LicenseRef-Proprietary"` in `[workspace.package]`. No OSS license is
granted; do not publish the engine crates. The IPC bindings package
`@ceralive/cerastream` is published to npm as the public control-plane contract.

## Golden fixtures

`tests/fixtures/pipelines/` holds 126 **read-only** GStreamer pipeline files copied
from `ceracoder@67c80fe`. They are the boot-parity reference corpus; integrity is
enforced by `cargo test` via `crates/cerastream/tests/fixtures_guard.rs`. See
[`tests/fixtures/pipelines/README.md`](tests/fixtures/pipelines/README.md).

## Documentation

| Doc | What |
|-----|------|
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | Crate map, threading model, data flow, transition plan (4 diagrams) |
| [`docs/CRATES.md`](docs/CRATES.md) | The approved six-crate set + the add-a-crate policy |
| [`docs/adr/ADR-0001-transport-boundary.md`](docs/adr/ADR-0001-transport-boundary.md) | encoder ↔ transport boundary (`appsink → libsrt FFI`, `Transport` trait) |
| [`docs/adr/ADR-0002-control-ipc.md`](docs/adr/ADR-0002-control-ipc.md) | control-IPC wire format (JSON-RPC 2.0 / NDJSON over UDS) |
| [`docs/adr/schema.md`](docs/adr/schema.md) | v1 IPC message inventory (Zod-first) |
| [`docs/boot-parity-gate.md`](docs/boot-parity-gate.md) | the cutover gate (`tests/boot-parity.sh`) |
| [`docs/notes/cloud-obs-compat.md`](docs/notes/cloud-obs-compat.md) | cloud-OBS ingest compatibility review |
