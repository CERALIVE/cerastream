# Approved crate set

cerastream is a Cargo workspace of **exactly six crates** (five libraries + one
binary). This set is a **guardrail**, fixed at scaffold time (Task 16) and derived
from the Task 2 PoC crate-boundary analysis — recorded permanently in
`docs/ARCHITECTURE.md` §1.

> **Adding a crate later requires written justification in the PR description.**
> Six is the ceiling. A seventh crate is a deliberate architecture change, not a
> convenience — justify the new seam, why it cannot live in an existing crate, and
> update this file and `docs/ARCHITECTURE.md` §1 in the same PR.

| Crate | Kind | One-line justification |
|-------|------|------------------------|
| `cerastream-core` | lib | Owns the programmatic GStreamer graph, the `fallbackswitch` input switcher, and the appsink callback — the engine other crates wire into. |
| `cerastream-hal` | lib | Isolates hardware variance: `match`-only encoder selection + `GstDeviceMonitor` discovery, so no dynamic plugin loading leaks into the engine. |
| `cerastream-transport` | lib | The `Transport` trait + libsrt FFI boundary (ADR-0001); the single seam every egress (`SrtDirect`/`SrtlaFeed`/`Rtmp`/`Rist`) lands behind. |
| `cerastream-bitrate` | lib | The 20 ms control loop + ported balancers; separated so the bitrate invariant (≥300 Kbps floor, EC8) is testable without the pipeline or transport. |
| `cerastream-ipc` | lib | The public control plane (ADR-0002): JSON-RPC/NDJSON + preview socket + Tokio runtime; the only crate whose schema is a public contract. |
| `cerastream` | bin | Entry point: parses config, wires the five libs, runs `cerastream.service`. The only crate that names every other. |

## Dependency direction

```
cerastream (bin) ─▶ core, hal, transport, bitrate, ipc
hal, transport, bitrate, ipc ─▶ core        (core types only)
core ─▶ (nothing cerastream-specific)
```

`core` depends on nothing internal; `hal`/`transport`/`bitrate`/`ipc` depend on
`core` types only; the bin is the only crate that names all five. This keeps each
crate independently testable (ARCHITECTURE §1).

## Versioning

All crates share one CalVer version (`YYYY.MINOR.PATCH`) set in
`[workspace.package]`, mirroring the CeraUI Debian package convention
(`CeraUI/docs/APT_VERSION_CONTROL.md`). They are bumped together; the npm bindings
package `@ceralive/cerastream` tracks the IPC schema version separately (ADR-0002 §4).
