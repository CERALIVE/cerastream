# Changelog

All notable changes to `@ceralive/cerastream` are documented here. The npm semver
is the **schema's source of truth** (ADR-0002 §4): within protocol major
`cerastream-ipc/1` the surface is additive-only; any removal or semantic change of
an existing field bumps both the protocol major and the npm major.

## [0.1.0-stub] — 2026-06-10

Contract-first **type stub** + IPC schema (plan Task 17). This release is the
public contract every downstream task derives from — the Rust IPC server
(Task 22), the bindings implementation (Task 31), and the CeraUI cutover
(Task 32). The schema is real and frozen; the client/transport is not yet
implemented.

### Added

- **JSON-RPC 2.0 envelope schemas** (`envelope.ts`): request / response / error /
  event + the mandatory `hello` handshake.
- **Unified engine config** (`types.ts`): `cerastreamConfigSchema` — `start`
  params ARE this config, so wire shape and stored profile cannot drift.
- **The eight v1 method schemas** (`messages.ts`): `start`, `stop`,
  `reload-config`, `set-bitrate`, `switch-input`, `list-devices`,
  `subscribe-events`, `preview-session` — each with params + result Zod schemas
  and inferred types, matched byte-for-byte to `schema.md`.
- **The seven event payload schemas** (`events.ts`): `status`, `switch`,
  `device`, `bitrate`, `srt-stats`, `error`, `preview`, plus a discriminated-union
  `eventParamsSchema` and the full `cerastreamEventSchema` envelope.
- **Two-tier error codes** (`errors.ts`): Tier 1 RPC string codes (8) with numeric
  mappings; Tier 2 runtime codes (7) mapping 1:1 onto CeraUI's
  `PROCESS_ERROR_CODES`.
- **Domain types**: stream state, input mode, balancer algorithm, media class,
  preview tier, capture device, SRT stats.
- **Wire/runtime constants** (`constants.ts`): protocol version, socket paths +
  names, IPC dir + env override, 1 MiB line cap, config defaults.
- **Client surface** (`client.ts`): `CerastreamClient` interface (settled method
  surface) + `connect()` factory stub.
- **Path/exec helpers** (`paths.ts`): socket-path + engine-exec resolution stubs.
- **`NotImplementedError`**: thrown by every stub body so callers fail loud.

### Stub honesty

Every executable function (`connect` + the path/exec helpers) throws
`NotImplementedError`. No behavior is implemented — Wave-3 Rust tasks consume the
**schema**, not behavior. Enforced by `tests/stub-honest.test.ts`.

[0.1.0-stub]: #010-stub--2026-06-10
