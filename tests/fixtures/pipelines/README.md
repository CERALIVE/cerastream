# Golden pipeline fixtures

These **126** GStreamer pipeline files originated as copies of `ceracoder/pipeline/`.
The 83 non-RK3588 files remain verbatim. Phase 7 intentionally regenerates changed
RK3588 shapes from the island builder, retaining the original files in git history.

| Field | Value |
|-------|-------|
| Origin repo | `CERALIVE/ceracoder` |
| Origin path | `ceracoder/pipeline/` |
| Origin commit | `ceracoder@67c80fe738186f6a4a5dd79bc502894f2b05e56d` |
| File count | 126 (`generic` 11, `jetson` 47, `n100` 25, `rk3588` 43) |
| Status | **Generated/frozen** — never hand-edit, never symlink |

## Island refresh (P7-SHAPES)

Base: cerastream `93a9e5f930d11c7cbda9c53d61c4f413cfaadca5`.
`REGENERATE=1 cargo test -p cerastream-core --test golden_fixtures` validates all
graphs before writing changed RK3588 launch strings and the checksum manifest.
It cannot rewrite non-RK3588 files. Historical node/card identities are supplied
explicitly by the test, never restored as engine defaults. Changes are converter
normalization, UVC parser/split-mode retirement, and the separately authorized
explicit SRT demux/video/AAC topology; see
[phase7.md](../../../docs/media-island/ledger/phase7.md).

## Why these exist

cerastream replaces the C `ceracoder` encoder (see `docs/ARCHITECTURE.md`). For the
boot-parity cutover (`docs/boot-parity-gate.md`) cerastream must produce equivalent
pipelines for the same inputs. These fixtures pin ceracoder's known-good pipelines so
that parity work has a stable, immutable reference.

## Rules

- **Copies, not symlinks.** They must stand alone — the repo builds and tests
  standalone in CI with no `ceracoder/` checkout present (AGENTS.md Rule D).
- **Do not edit.** Any add / remove / mutation must be a deliberate corpus refresh:
  re-copy from a named ceracoder commit, regenerate `fixtures.sha256`, and record the
  new origin SHA in the table above.
- **Integrity is enforced.** `fixtures.sha256` is verified by the Rust guard test
  `crates/cerastream/tests/fixtures_guard.rs` (`cargo test`). An accidental edit is a
  hard CI failure.

## Regenerating the checksum manifest (only on an intentional refresh)

```bash
cd tests/fixtures/pipelines
find . -type f -not -name 'fixtures.sha256' -not -name 'README.md' | sort \
  | xargs sha256sum > fixtures.sha256
sha256sum -c fixtures.sha256        # must report all OK
```

## Golden fixtures

`tests/fixtures/pipelines/` holds 126 GStreamer pipeline fixtures, originally copied
from `ceracoder@67c80fe`. Non-RK3588 files remain byte-frozen; the authorized island
refresh regenerates changed RK3588 shapes from the builder. Integrity is
enforced by `cargo test` via `crates/cerastream/tests/fixtures_guard.rs`. See
[`tests/fixtures/pipelines/README.md`](README.md).

The graph builder is held to this corpus by the equivalence test
`crates/cerastream-core/tests/golden_fixtures.rs`: each fixture is parsed (in tests
only) into a normalized graph signature and matched against the builder's output for
the same inputs. **125/126 are reproduced exactly; 1 carries a documented waiver**
([`tests/fixtures/WAIVERS.md`](../WAIVERS.md), cap 12). The signature
checks element set, semantic roles, caps (resolution/framerate/format/profile),
source identity, audio encoder + bitrate, and link topology (incl. demux/decode
branches and the mux fan-in); it abstracts encoder rate-control tuning, which is not
part of graph identity (see `crates/cerastream-core/src/graph/signature.rs`).
