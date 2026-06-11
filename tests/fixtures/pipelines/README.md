# Golden pipeline fixtures — READ ONLY

These **126** GStreamer pipeline files are verbatim copies of `ceracoder/pipeline/`,
captured as a frozen parity corpus for cerastream.

| Field | Value |
|-------|-------|
| Origin repo | `CERALIVE/ceracoder` |
| Origin path | `ceracoder/pipeline/` |
| Origin commit | `ceracoder@67c80fe738186f6a4a5dd79bc502894f2b05e56d` |
| File count | 126 (`generic` 11, `jetson` 47, `n100` 25, `rk3588` 43) |
| Status | **READ-ONLY** — never edit, never symlink |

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
