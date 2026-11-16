# cerastream TypeScript bindings

Parent: [Workspace rules](https://github.com/CERALIVE/ceralive/blob/master/AGENTS.md)
Engine: [cerastream rules](https://github.com/CERALIVE/cerastream/blob/main/AGENTS.md)

## ROLE

Public Zod-first IPC schemas, inferred types and Bun-native client for
`@ceralive/cerastream`. Call a version published only once the npm registry lists it.

## STRUCTURE

- `src/` — schemas, client and transport
- `tests/` — schema, skew, conformance and live-engine guards
- `fixtures/` — Rust-generated IPC corpus
- `dist/` — generated package output
- `docs/` — preserved subsystem contracts

## COMMANDS

```bash
bun install --frozen-lockfile
bun run lint
bun run typecheck
bun test
bun run build
# From the repository root, before live-engine tests:
cargo build -p cerastream-ipc --example ipc-echo-server
cargo test -p cerastream-ipc
```

## WHERE TO LOOK

Before changing anything else here, open [docs/agents/README.md](docs/agents/README.md)
and read the contract for the subsystem you touch.

| Code path or task  | Contract                                                   |
| ------------------ | ---------------------------------------------------------- |
| Preamble           | [overview.md](docs/agents/overview.md)                     |
| OVERVIEW           | [overview-2.md](docs/agents/overview-2.md)                 |
| PUBLIC API SURFACE | [public-api-surface.md](docs/agents/public-api-surface.md) |
| SOURCE OF TRUTH    | [source-of-truth.md](docs/agents/source-of-truth.md)       |
| CONVENTIONS        | [conventions.md](docs/agents/conventions.md)               |
| COMMANDS           | [commands.md](docs/agents/commands.md)                     |
| TESTS              | [tests.md](docs/agents/tests.md)                           |
| ANTI-PATTERNS      | [anti-patterns.md](docs/agents/anti-patterns.md)           |

## HARD RULES

- Publish bindings before consumer use; import exported producer types, never shadow wire shapes.
- Preserve additive-only IPC major behavior and frozen exports; breaking semantics bump protocol and npm majors.
- Update schema.md, Rust and Zod together; wire-schema and CalVer package versions are separate axes.
- Never default missing telemetry to zero or manufacture switch targets from the idle catalog.
- request-keyframe.applied reports event acceptance, not proof of an encoded IDR.
- No any, native/node-gyp dependencies or sibling link: dependencies; keep the Bun-native transport.
- Never hand-edit dist/ or fixtures/ipc/; build dist and regenerate fixtures with cargo test -p cerastream-ipc.
- Live tests use ipc-echo-server or CERASTREAM_TEST_ENGINE, never auto-pick target/*/cerastream.
- Keep tests and conformance assertions intact; unrun hardware or unpublished packages stay explicitly unqualified.
- Nothing here may reference a filesystem path above the repository checkout root.
