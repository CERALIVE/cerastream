# IPC conformance fixtures (generated — do not edit)

Cross-language conformance corpus for the cerastream control IPC (ADR-0002).

These files are **generated** by the Rust IPC server:

```bash
cargo test -p cerastream-ipc        # crates/cerastream-ipc/tests/conformance.rs
```

That test serializes a canonical sample of every v1 message (params + result), the
seven events, and the three envelope shapes, writing one JSON file per fixture plus
`manifest.json` (the index the TS test iterates). Output is deterministic, so a clean
re-run produces no diff.

Both languages agree over these exact bytes:

- **Rust** round-trips each fixture (serialize → read back → deserialize) in
  `tests/conformance.rs`.
- **TypeScript** parses each fixture against the matching Zod schema in
  `tests/ipc-conformance.test.ts` (run with `bun test`).

To change a message shape: edit the Rust `serde` type, the Zod schema, and
`docs/adr/schema.md` together, then re-run `cargo test -p cerastream-ipc` to
regenerate. Never hand-edit these files.
