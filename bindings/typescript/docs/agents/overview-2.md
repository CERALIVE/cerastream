<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## OVERVIEW

Package `@ceralive/cerastream` — the **public control-IPC contract** for the
cerastream Rust streaming engine: Zod-first schemas + inferred TypeScript types +
a `CerastreamClient` interface for the JSON-RPC 2.0 / NDJSON control plane
(ADR-0002).

**Decision 13:** this is a CI-published npm package, **NOT** a sibling `link:`
dep. CeraUI's backend (Task 32) and the Rust IPC server (Task 22) both derive
from this contract; the Rust `serde` types mirror these schemas — the JSON shape
on the wire is the contract, not any Rust type.

**Schema frozen; client implemented (Task 31).** Schemas/types/constants are real
and **frozen**. `connect()` + the path/exec/config helpers now drive that contract
over a Bun-native NDJSON/UDS transport (no native deps). `NotImplementedError`
stays exported (frozen surface) but guards nothing. npm version is CalVer
(`2026.9.7`); the wire-schema version (`SCHEMA_VERSION`) is a separate,
cross-language-pinned axis — see `CHANGELOG.md` "Versioning".

