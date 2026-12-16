# IPC conformance fixtures (generated — do not edit)

Cross-language conformance corpus for the cerastream control IPC (ADR-0002).

These files are **generated** by the Rust IPC server:

```bash
cargo test -p cerastream-ipc        # crates/cerastream-ipc/tests/conformance.rs
```

That test serializes a canonical sample of every v1 message (params + result), the
events, and the three envelope shapes, writing one JSON file per fixture plus
`manifest.json` (the index the TS test iterates). Output is deterministic, so a clean
re-run produces no diff.

Both languages agree over these exact bytes:

- **Rust** round-trips each fixture (serialize → read back → deserialize) in
  `tests/conformance.rs`.
- **CeraUI** syncs these files into `packages/cerastream` with
  `scripts/sync-fixtures.ts`. Its `tests/ipc-conformance.test.ts` parses each
  fixture against the matching Zod schema.

To change a message shape, update the Rust `serde` type and `docs/adr/schema.md`,
then regenerate with `cargo test -p cerastream-ipc`. Once the producer is on
main, sync the fixtures and update the Zod mirror in CeraUI. Never hand-edit
these files.
