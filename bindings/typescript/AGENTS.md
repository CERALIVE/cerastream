# cerastream/bindings/typescript

Prepared `2026.9.11` / schema `0.21.0` [PARTIAL]: `captureStatusSchema` is an
optional status child with open output-token strings and `.catch(undefined)` to
retain the event when the block is malformed. Its known-value tuples and guards
are exported, while `failoverRatePolicyInputSchema` closes the sender's policy
selection. Switch targets carry optional real-source geometry/rate; the 65 s
internal transition bound mirrors IPC. `tests/capture-status-skew.test.ts` freezes
the pre-change schemas and checks unknown tokens/invalid blocks. Not yet
published: consumer pin upgrades must await the registry artifact.

Prepared `2026.9.10` / schema `0.20.0` additionally carries optional
`ActiveEncode.skip_to_live`: session-cumulative age-based RAM backlog discards,
including passthrough. Never default absence to zero or treat zero as loss-free
delivery. Reconnect preserves it, session replacement resets it. Tests:
`tests/skip-to-live.test.ts`; full contract in `docs/notes/skip-to-live-observability.md`
at the repository root. Publish before consumer use; nothing is published here.

Parent: [../../AGENTS.md](../../AGENTS.md)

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

## PUBLIC API SURFACE

`requestKeyframeResultSchema.applied` is a boolean: `true` means the upstream
force-key-unit event sent into the encoder's src pad was accepted, `false` means
refused. Neither is an IDR-production acknowledgement. The former `z.literal(true)`
rejected honest refusal replies; `tests/request-keyframe.test.ts` covers both
outcomes and rejects missing/non-boolean values. Publish the corrected bindings
before a consumer relies on refusal results; package 2026.9.6 rejects them.
Package 2026.9.7 carries this correction without changing schema 0.18.0.

Schema **0.18.0** belongs to package **2026.9.6** (engine release **2026.9.3**).
`session-switch.ts` exports `sessionSwitchTargetKindSchema`,
`sessionSwitchTargetSchema`, `listSwitchTargetsParamsSchema`,
`listSwitchTargetsResultSchema` and their inferred types through the package root
and generated `dist/session-switch.js`. `client.listSwitchTargets()` queries the
current graph; `activeEncodeSchema.switch_targets` preserves its optional roster.
Missing means unknown/legacy, `[]` means no targets. Passthrough/composition must
never derive synthetic targets from the idle catalog. Publish before consumption;
matching package-version text is not evidence of matching installed schemas.

Schema 0.17.0 / package 2026.9.5 introduced HDMI-RX capture causes
`unsupported-format`, `interlaced-unsupported`, and `source-changed` in
`captureCauseSchema`. No new process-error code or event topic was introduced.
The last value identifies a source-event-triggered bounded capture renegotiation.

Full enumeration: [`API.md`](./API.md) (the F1 audit reference). Summary:

| Module | Exports |
|--------|---------|
| `constants.ts` | protocol/socket/version constants, config defaults, 1 MiB line cap |
| `errors.ts` | `NotImplementedError`, `CerastreamRpcError`/`CerastreamConnectionError`/`CerastreamTimeoutError`, typed capture causes, Tier 1 RPC codes, Tier 2 runtime codes |
| `envelope.ts` | JSON-RPC request/response/error/event + `hello` schemas |
| `types.ts` | domain enums, unified `cerastreamConfigSchema`, device/stats |
| `messages.ts` | the 8 v1 methods (params + result), the additive `switch-audio` / `get-capabilities` / `change-config` schemas, `requestSchemas`, `V1_METHODS` |
| `events.ts` | the 9 event payloads (incl. additive `audio-level`, `config-change`), `eventParamsSchema`, `EVENT_TOPICS` |
| `paths.ts` | socket-path + engine-exec helpers |
| `config.ts` | persisted-config write/read/serialize/migrate helpers |
| `client.ts` | `CerastreamClient` interface + `connect()` factory (Bun-native UDS) |
| `transport.ts` | internal NDJSON/UDS line framing (not exported from index) |

## SOURCE OF TRUTH

Prepared for package **2026.9.8**: `changeConfigParamsSchema.composition` accepts explicit
null as a transactional disable, distinct from omission. The generated Rust
conformance fixture and `tests/composition-disable.test.ts` preserve it. No
consumer may rely on this until `bindings-v2026.9.8` is published and its registry
artifact is verified. Import the exported `ChangeConfigParams`, never shadow it.

- Protocol decision: [`../../docs/adr/ADR-0002-control-ipc.md`](../../docs/adr/ADR-0002-control-ipc.md)
- v1 message inventory: [`../../docs/adr/schema.md`](../../docs/adr/schema.md)

Message/event shapes here are matched byte-for-byte to `schema.md`. Change the
schema there first, then mirror it here in the same change.

## CONVENTIONS

- **Zod-first**, following the ceracoder bindings convention (`z.object` /
  `z.enum` / `z.infer`). snake_case domain field names — never engine internals.
- **Additive-only** within protocol major `cerastream-ipc/1` (ADR-0002 §4): new
  optional fields / methods / events are minor; any removal or semantic change
  bumps both the protocol major and the npm major. Exported surface is **frozen**.
- **No `any`.** Strict TS (`noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`).
- **Bun-native runtime.** The client/transport use Bun sockets only — no
  node-gyp/native deps, no `gst`/FFI. Keep the published surface dependency-free.

## COMMANDS

```bash
bun install
bun run typecheck   # tsc --noEmit
bun run lint        # biome check . (shared @ceralive/biome-config canon)
bun test            # 6 guard suites (see TESTS); the live-engine suite self-skips
                    # unless an engine binary is present (see below)
bun run build       # emit dist/
```

The live-engine suite spawns a real control server. To run it, build the engine
example first (the CI `bindings-live` job does this):

```bash
cargo build -p cerastream-ipc --example ipc-echo-server   # from the repo root
cd bindings/typescript && bun test                        # live suite now runs
# or point at Task 29's real engine once its run-CLI is settled:
CERASTREAM_TEST_ENGINE=/path/to/cerastream bun test
```

## TESTS

| File | Guards |
|------|--------|
| `tests/schema-roundtrip.test.ts` | every envelope/message/event sample parses + re-parses stably |
| `tests/contract-count.test.ts` | 8 methods + 7 events + 8/7 error codes all represented (count assertion) |
| `tests/cerastream-bindings-skew.test.ts` | **template** Task 32 lifts into CeraUI — guards the exact import surface |
| `tests/ipc-conformance.test.ts` | parses every Rust-emitted fixture against the matching Zod schema, **both directions** (decode + re-encode == engine bytes) |
| `tests/client-helpers.test.ts` | path/config helper behavior + `connect` fails loud with `CerastreamConnectionError` |
| `tests/client-live.test.ts` | live-engine E2E: hello → subscribe → start → set-bitrate → switch → stop (self-skips with no engine) |
| `tests/transport-reconnect.test.ts` | auto-reconnect re-handshakes + re-subscribes after a drop; backoff is bounded |

The `fixtures/ipc/` corpus is **generated** by the Rust IPC server
(`crates/cerastream-ipc/tests/conformance.rs`) and committed — never hand-edit it.
It is the shared bytes both languages round-trip; regenerate via
`cargo test -p cerastream-ipc`.

## ANTI-PATTERNS

- Don't add a sibling `link:` from CeraUI to this package — it is an npm package
  by design (Decision 13).
- Don't add a native/node-gyp dependency — the transport is Bun-native by design.
- Don't remove/rename an exported symbol — frozen surface; additive-only.
- Don't auto-pick `target/*/cerastream` for the live test — its run-CLI is owned
  by Task 29; use the `ipc-echo-server` example or `CERASTREAM_TEST_ENGINE`.
- Don't let the schema drift from `schema.md` — update both together.
- Don't edit `dist/` — generated by `bun run build`.
- Rule D: nothing here may reference a path above this repo's checkout root.
