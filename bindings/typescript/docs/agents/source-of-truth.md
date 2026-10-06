<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## SOURCE OF TRUTH

Prepared for package **2026.9.8**: `changeConfigParamsSchema.composition` accepts explicit
null as a transactional disable, distinct from omission. The generated Rust
conformance fixture and `tests/composition-disable.test.ts` preserve it. No
consumer may rely on this until `bindings-v2026.9.8` is published and its registry
artifact is verified. Import the exported `ChangeConfigParams`, never shadow it.

- Protocol decision: [`../../docs/adr/ADR-0002-control-ipc.md`](../../../../docs/adr/ADR-0002-control-ipc.md)
- v1 message inventory: [`../../docs/adr/schema.md`](../../../../docs/adr/schema.md)

Message/event shapes here are matched byte-for-byte to `schema.md`. Change the
schema there first, then mirror it here in the same change.

