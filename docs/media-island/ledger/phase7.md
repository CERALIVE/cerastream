# Phase 7 — builder simplification [EXISTS]

Base: `93a9e5f930d11c7cbda9c53d61c4f413cfaadca5`. This change requires the
first-party GStreamer package and the media island; it does not claim a new board pass.

| Row | Decision | Evidence / boundary |
| --- | --- | --- |
| P7-TEE | **DEFERRED** — retain `preview/mpp_tap.rs` unchanged. | `c2dd9cc:docs/notes/rk3588-mpp-tee-allocation.md:7–12,141–151` on `docs/rk3588-mpp-tee-allocation-note` records continuing software conversion and requires post-tee import proof; island preview-tee DMA-BUF FD/pool identity evidence is missing. |
| P7-PREFLIGHT | **DEFERRED** — retain both encoder preflight files and lifecycle placement unchanged. | `93a9e5f:docs/notes/hardware-validation.md:438–475` records child-isolation and synthetic encoder evidence, not a clean unisolated rejection of 4K59.94 H.265 on the island without SIGSEGV or wedge. |
| P7-CONVERTER | Retire the pre-island V4L2 converter identity/IOCTL/fallback layer. | PR #148 (`6d4ca9b`) supplies `rgaconvert` and the existing `no_silicon_converter` refusal; the island is now the only supported configuration. The READY trial remains mandatory. |
| P7-DEVICES | Retire fixed RK3588 video nodes and the `hw:5` audio default. | Owner authorization separates a required capture device from an optional legacy default; override → stable-identity probe → typed refusal remains the selection contract. Non-RK3588 defaults remain frozen. |
| P7-SHAPES | Retire split-mode decoder dimensions/`format=11` and SRT autodecode. | Owner authorization includes explicit SRT demux/video/AAC decode topology in addition to converter-only fixture changes. No non-RK3588 fixture refresh is authorized. |

The unsafe gate is scoped to files changed by this refactor, not the whole capture
path. The already-reviewed HDMI negotiation IOCTLs in `capture/hdmirx/node.rs`
are outside this change. Neither deferred workaround is retired by that scope.

## Structure and fixture accounting

Physical LOC (including comments/tests, the original requested metric):

| File | Before | After |
| --- | ---: | ---: |
| `graph/builder.rs` | 989 | 402 |
| `graph/templates/rk3588.rs` | 246 | 158 |
| `capture_normalization.rs` | 139 | 113 |
| `engine/capture_converter.rs` | 243 | 0 |
| **Requested total** | **1,617** | **673 (41.62%)** |

This is not a claim that all 944 lines disappeared: 503 lines of retained builder
tests moved to `graph/builder/tests.rs`, and 55 lines of retained READY-trial logic
live in `engine/converter_preflight.rs`. Including both companion files gives
1,231 lines (76.13% of the old total). The production builder retains `Ctx`, `Seq`,
`build`, `build_probed`, capture-leg and passthrough assembly. Its one
platform/source dispatch now supplies default GOP frame rate and silicon auditing.
The island template has no framerate-threshold or geometry-dependent decoder arm.

All 43 RK3588 golden files were generated in one invocation. All 83 non-RK3588
files stay byte-identical to the captured pre-island hashes; the exact diff-set test
enforces both facts. Three RK3588 cells change in the separate 64-cell matrix.
The generated launch form also exposes pre-existing builder `rc-mode=cbr` and
frame-rate-derived `gop` values that the old ceracoder signatures abstracted away;
the encoder constructors and their property values have not changed in this work.
Whitespace, declaration ordering and property ordering follow the deterministic
renderer rather than the original handwritten ceracoder layout.

## Verification (development host, not a board pass)

- `cargo test --workspace`: **1,263 passed, 0 failed, 3 pre-existing ignored**.
  Includes the default 60-second real-SRT lifecycle soak, the 126-fixture corpus
  (**125 equivalent, 1 existing N100 waiver**), exact RK-only diff-set assertion,
  and default-mode catalog drift test (**70 generated shapes**).
- `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all -- --check`: clean.
- Bindings on pinned Bun **1.4.0**: lint, typecheck and build pass; **168 tests pass,
  0 fail**, including unchanged IPC conformance. No binding or schema file changed.
- `NV16M|Nv16M|V4l2PreferredIdentity|v4l2video|VIDIOC_QUERYCAP` over `crates/`:
  **empty**. `unsafe` over changed/new Rust files: **empty**. All 24 changed/new
  Rust files have clean LSP error diagnostics.
- Manual `dump-pipeline`: island SRT emits explicit demux/video/AAC chains;
  generic Cam Link retains software conversion; island HDMI without a device
  returns the typed missing-device error (exit 1).

The first full-suite attempt exceeded the command tool's 120-second timeout,
without a test failure. The complete run used a 300-second tool timeout; no test
duration or assertion was shortened. The existing hotplug test logs a denied
`modprobe` on this unprivileged host; that does not establish a new hardware pass.
Both evidence-gated retirements above remain DEFERRED. Full local transcripts
are in the gitignored `test-results/phase7/` directory.
