# Preserved agent contracts

Read the contract for the subsystem you touch before making a change.
Original text is preserved; dated qualification limits remain in force.

| Original heading | Contract | Governed paths / scope |
|---|---|---|
| Preamble | [overview.md](overview.md) | ` / schema `, `docs/notes/skip-to-live-observability.md`, `tests/capture-status-skew.test.ts`, `tests/skip-to-live.test.ts` |
| OVERVIEW | [overview-2.md](overview-2.md) | `@ceralive/cerastream` |
| PUBLIC API SURFACE | [public-api-surface.md](public-api-surface.md) | ` / `, `dist/session-switch.js`, `tests/request-keyframe.test.ts` |
| SOURCE OF TRUTH | [source-of-truth.md](source-of-truth.md) | `../../docs/adr/ADR-0002-control-ipc.md`, `../../docs/adr/schema.md`, `tests/composition-disable.test.ts` |
| CONVENTIONS | [conventions.md](conventions.md) | ` / `, `cerastream-ipc/1` |
| COMMANDS | [commands.md](commands.md) | Subsystem contract described in this section |
| TESTS | [tests.md](tests.md) | `crates/cerastream-ipc/tests/conformance.rs`, `fixtures/ipc/`, `tests/cerastream-bindings-skew.test.ts`, `tests/client-helpers.test.ts`, `tests/client-live.test.ts`, `tests/contract-count.test.ts`, `tests/ipc-conformance.test.ts`, `tests/schema-roundtrip.test.ts` |
| ANTI-PATTERNS | [anti-patterns.md](anti-patterns.md) | `target/*/cerastream` |
