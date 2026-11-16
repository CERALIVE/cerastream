<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## SOURCE OF TRUTH

Package **2026.11.2 / schema 0.24.0** (published 2026-11-16) adds nullable `change-config.input_mode` and
`input_id`, gated by the exported `CAPTURE_SELECTION_CLEAR_FEATURE` in the running
engine's response. Omission retains; null clears; concrete values replace.
START remains unchanged. Package `2026.11.1` remains immutable with schema
`0.23.0`, without this addition. The device engine release that implements the
clears is separate and not yet published; consumers still gate on the running
engine's token.

Package **2026.9.8** (published 2026-09-17): `changeConfigParamsSchema.composition` accepts explicit
null as a transactional disable, distinct from omission. The generated Rust
conformance fixture and `tests/composition-disable.test.ts` preserve it. Import the exported `ChangeConfigParams`, never shadow it.

- Protocol decision: [`../../docs/adr/ADR-0002-control-ipc.md`](../../../../docs/adr/ADR-0002-control-ipc.md)
- v1 message inventory: [`../../docs/adr/schema.md`](../../../../docs/adr/schema.md)

Message/event shapes here are matched byte-for-byte to `schema.md`. Change the
schema there first, then mirror it here in the same change.
