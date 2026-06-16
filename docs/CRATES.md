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
| `cerastream-core` | lib | Owns the programmatic GStreamer graph, the `fallbackswitch` input switcher, the `sources` module (source-leg builders + `GstDeviceMonitor` hotplug discovery), and the appsink callback — the engine other crates wire into. |
| `cerastream-hal` | lib | Isolates hardware variance: `match`-only encoder selection, so no dynamic plugin loading leaks into the engine. |
| `cerastream-transport` | lib | The `Transport` trait + libsrt/librist FFI boundary (ADR-0001); the single seam every egress (`SrtDirect`/`SrtlaFeed`/`Rtmp`, and `Rist` — librist simple profile behind the `rist` feature) lands behind. |
| `cerastream-bitrate` | lib | The 20 ms control loop + ported balancers; separated so the bitrate invariant (≥300 Kbps floor, EC8) is testable without the pipeline or transport. |
| `cerastream-ipc` | lib | The public control plane (ADR-0002): JSON-RPC/NDJSON + preview socket + Tokio runtime; the only crate whose schema is a public contract. |
| `cerastream` | bin | Entry point: parses config, wires the five libs, runs `cerastream.service`. The only crate that names every other. |

## Dependency direction

```
cerastream (bin) ─▶ core, hal, transport, bitrate, ipc
hal, transport, bitrate ─▶ core             (core types only)
core ─▶ ipc                                 (implements cerastream-ipc::EngineControl, Task 29)
core ─▶ (nothing else cerastream-specific)
ipc  ─▶ (nothing internal — standalone public contract)
```

`core` depends on nothing internal except the `cerastream-ipc::EngineControl` seam it
implements; `hal`/`transport`/`bitrate` depend on `core` types only; the bin is the
only crate that names all five. `cerastream-ipc` is **standalone** — it is the public
contract crate and defines `EngineControl`, so the ipc↔core edge points **core → ipc**
(not ipc → core). That inversion (from the original scaffold's `ipc → core`) is what
lets the engine implement the trait without a dependency cycle, and keeps the
public-contract crate free of engine internals. Each crate stays independently
testable (ARCHITECTURE §1) — `ipc` against a mock `EngineControl`.

## Versioning

All crates share one CalVer version (`YYYY.MINOR.PATCH`) set in
`[workspace.package]`, mirroring the CeraUI Debian package convention
(`CeraUI/docs/APT_VERSION_CONTROL.md`). They are bumped together; the npm bindings
package `@ceralive/cerastream` tracks the IPC schema version separately (ADR-0002 §4).

## Audio codec support (v1)

Decision recorded from the golden-fixture audio inventory (the 126-pipeline corpus
in `tests/fixtures/pipelines/`, parsed by `crates/cerastream-core/tests/golden_fixtures.rs`):

| Encoder | Fixtures | Where | v1 |
|---------|---------:|-------|----|
| `voaacenc` (AAC) | 116 | hardware platforms (jetson/n100/rk3588), generic `audio_only`, every `test_pattern`, RTMP/SRT re-encode | **supported** |
| `avenc_aac` (AAC, libav) | 10 | generic software path (`x264_*` camlink/v4l_mjpeg) | **supported** |
| `opusenc` (Opus) | 0 | — | selectable, no golden coverage |

**v1 ships AAC.** The graph builder (`cerastream-core::graph`) emits AAC by
default: `avenc_aac` on the generic software platform (matching ceracoder's
`bitrate = audio_bitrate + 3072` libav quirk) and `voaacenc` on the hardware
platforms. RTMP/SRT ingest decode incoming AAC (`avdec_aac`) and re-encode to AAC.
Audio bitrate follows the corpus: `64000` at 480p, `128000` otherwise.

**Opus** is a selectable `AudioCodec::Opus` for realization on hosts without an
AAC encoder (it is exercised only by the live-graph integration test fallback);
no golden fixture uses it, so it is additive and carries no parity obligation.
Promoting Opus to a first-class output is a future change with its own fixtures.
