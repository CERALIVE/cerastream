# Approved crate set

cerastream is a Cargo workspace of **exactly seven crates** (five libraries, one
binary and one test-only library). This set is a **guardrail**, fixed at scaffold time (Task 16) and derived
from the Task 2 PoC crate-boundary analysis — recorded permanently in
`docs/ARCHITECTURE.md` §1.

> **Adding a crate later requires written justification in the PR description.**
> Seven is the ceiling. An eighth crate is a deliberate architecture change, not a
> convenience — justify the new seam, why it cannot live in an existing crate, and
> update this file and `docs/ARCHITECTURE.md` §1 in the same PR.

| Crate | Kind | One-line justification |
|-------|------|------------------------|
| `cerastream-core` | lib | Owns the programmatic GStreamer graph, the `fallbackswitch` input switcher, the `sources` module (source-leg builders + `GstDeviceMonitor` hotplug discovery), and the appsink callback — the engine other crates wire into. |
| `cerastream-hal` | lib | Isolates hardware variance: `match`-only encoder selection, so no dynamic plugin loading leaks into the engine. |
| `cerastream-transport` | lib | The `Transport` trait + libsrt/librist FFI boundary (ADR-0001); the single seam every egress (`SrtDirect`/`SrtlaFeed`/`Rtmp`, and `Rist` — librist simple profile behind the `rist` feature) lands behind. |
| `cerastream-bitrate` | lib | The 20 ms control loop + ported balancers; separated so the bitrate invariant (≥300 Kbps floor, EC8) is testable without the pipeline or transport. |
| `cerastream-ipc` | lib | The public control plane (ADR-0002): JSON-RPC/NDJSON + Tokio runtime; the only crate whose schema is a public contract. |
| `cerastream` | bin | Entry point: parses config, wires the five libs, runs `cerastream.service`. The only crate that names every other. |
| `cerastream-testkit` | lib, test-only | `skip!`: a test that lacks an element, a tool or a kernel module fails in CI and prints `SKIP` elsewhere. The tests of core, transport and the bin share it. Inside one of those crates it would be test code in a shipped library. |

## Dependency direction

```
cerastream (bin) ─▶ core, hal, transport, bitrate, ipc
hal, transport, bitrate ─▶ core             (core types only)
core ─▶ ipc                                 (implements cerastream-ipc::EngineControl, Task 29)
core ─▶ (nothing else cerastream-specific)
ipc  ─▶ (nothing internal — standalone public contract)
core, transport, cerastream (tests only) ─▶ testkit ─▶ (nothing)
```

`core` depends on nothing internal except the `cerastream-ipc::EngineControl` seam it
implements; `hal`/`transport`/`bitrate` depend on `core` types only; the bin is the
only crate that names all five. `testkit` is only ever a dev-dependency. `cerastream-ipc` is **standalone** — it is the public
contract crate and defines `EngineControl`, so the ipc↔core edge points **core → ipc**
(not ipc → core). That inversion (from the original scaffold's `ipc → core`) is what
lets the engine implement the trait without a dependency cycle, and keeps the
public-contract crate free of engine internals. Each crate stays independently
testable (ARCHITECTURE §1) — `ipc` against a mock `EngineControl`.

## Versioning

All crates share one CalVer version (`YYYY.MINOR.PATCH`) set in
`[workspace.package]`, mirroring the CeraUI Debian package convention
(`CeraUI/docs/APT_VERSION_CONTROL.md`). They are bumped together; the IPC schema version
is tracked separately by `SCHEMA_VERSION` in `cerastream-ipc` and `docs/adr/schema.md`.

## Audio switching (Phase 1.5)

`AudioSwitchGraph` (`crates/cerastream-core/src/switching/audio_graph.rs`) is the audio
mirror of the video `SwitchGraph`: it builds a live GStreamer sub-graph with two
caps-locked audio legs behind a `fallbackswitch`, driven by the `switch-audio` IPC method
(Task 18). Key properties:

- **Caps-lock per leg** — each audio source leg is caps-negotiated once at build time so
  the encoder never renegotiates on a switch (no PTS discontinuity from codec re-init).
- **Gap meter** — `switch_gap_ms()` reports the inter-packet gap at the switch point,
  validated by the A/V-sync harness (Task 21) to ≤ 40 ms (one audio frame period).
- **Best-effort construction** — `build_audio_switch()` in the engine returns `None` if
  the audio switcher cannot be built (e.g. no audio sources); a `None` result disables
  `switch-audio` without taking down the video stream.
- **IPC method** — `switch-audio` (additive, not in `V1_METHODS`) drives
  `AudioSwitchGraph::set_active()`; unknown `audio_input_id` returns
  `cerastream.audio.device_not_found` (-32006).

### A/V-sync validation harness

`crates/cerastream-core/tests/avsync_audio_switch.rs` (Task 21) is a purely-additive
test file (no src changes) that validates A/V-sync across an audio switch:

- Builds a real muxed-TS pipeline (`videotestsrc` + two `audiotestsrc` legs →
  `fallbackswitch` → `lamemp3enc`/`mpegaudioparse` → `mpegtsmux` → `filesink`), switches
  mid-stream, and ffprobes per-stream PTS.
- Pinned thresholds: `AUDIO_GAP_MAX_MS = 40`, `AV_PTS_DELTA_MAX_MS = 80`,
  `VIDEO_GAP_MAX_MS = 67`.
- Three tests: happy-path (real pipeline), desync-detection (mid-stream PTS step →
  174 ms gap detected), and synthetic unit test (pure PTS arrays, no pipeline).
- Skips gracefully if ffprobe or a required GStreamer element is absent.

## Audio codec support (v1)

Decision recorded from the golden-fixture audio inventory (the 126-pipeline corpus
in `tests/fixtures/pipelines/`, parsed by `crates/cerastream-core/tests/golden_fixtures.rs`):

| Encoder | Fixtures | Where | v1 |
|---------|---------:|-------|----|
| `voaacenc` (AAC) | 116 | hardware-platform fixture labels (`rk3588`/`n100`; `jetson` DEFERRED — not currently planned), generic `audio_only`, every `test_pattern`, RTMP/SRT re-encode | **supported** |
| `avenc_aac` (AAC, libav) | 10 | generic software path (`x264_*` camlink/v4l_mjpeg) | **supported** |
| `opusenc` (Opus) | 0 | — | selectable, no golden coverage |

**v1 ships AAC.** The graph builder (`cerastream-core::graph`) emits AAC by
default: `avenc_aac` on the generic software platform (matching ceracoder's
`bitrate = audio_bitrate + 3072` libav quirk) and `voaacenc` on the hardware
platforms. RTMP/SRT ingest decode incoming AAC (`avdec_aac`), and SRT ingest also Opus
(`opusdec`), and re-encode to AAC.
Audio bitrate follows the corpus: `64000` at 480p, `128000` otherwise.

**Opus** is a selectable `AudioCodec::Opus` for realization on hosts without an
AAC encoder (it is exercised only by the live-graph integration test fallback);
no golden fixture uses it, so it is additive and carries no parity obligation.
Promoting Opus to a first-class output is a future change with its own fixtures.

## Workspace

Seven crates (the approved set — see [`docs/CRATES.md`](CRATES.md)):

| Crate | Kind | Responsibility |
|-------|------|----------------|
| `cerastream-core` | lib | Programmatic GStreamer graph, appsink callback, source builders and shared device registry |
| `cerastream-hal` | lib | `match`-only encoder selection (no dynamic plugin loading) |
| `cerastream-transport` | lib | `Transport` trait + libsrt FFI (ADR-0001) |
| `cerastream-bitrate` | lib | 20 ms bitrate-control loop (adaptive / AIMD / fixed) |
| `cerastream-ipc` | lib | JSON-RPC 2.0 / NDJSON control plane (ADR-0002) |
| `cerastream` | bin | Entry point: wires the crates, runs `cerastream.service` |
| `cerastream-testkit` | lib, test-only | `skip!` for missing test dependencies |

The HAL's static [platform layer model](adding-a-platform.md#staged-layer-model)
is [PARTIAL]: the four production profiles delegate through private adapters for
encoder specs, defaults, capture converter factories and optional preview encoders.
Decoder preferences and strictness also read the chain. Engine assembly reads
Normalize for synthetic/network converters and scaler insertion, NetworkDecode
for declared decode versus autoplug, and Compose for compositor availability.
Encoder preflight uses Encode-provider provenance, runtime bitrate properties
come from the selected Encode provider (generic H.264 for forced x264), and
pixel-path reporting reads the plan's sealed policy.
