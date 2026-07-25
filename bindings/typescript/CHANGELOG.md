# Changelog

All notable changes to `@ceralive/cerastream` are documented here.

## Versioning — SemVer on top of CalVer

This package carries **two distinct version axes**; do not conflate them:

1. **Wire-schema version** — `PROTOCOL_VERSION` (`cerastream-ipc/1`) +
   `SCHEMA_VERSION`. This versions the JSON message shapes on the wire and is
   pinned **cross-language** with the Rust engine (`crates/cerastream-ipc`) and
   the conformance fixtures. Within protocol major `cerastream-ipc/1` the schema
   is **additive-only** (ADR-0002 §4): new optional fields/methods/events are
   backward-compatible; any removal or semantic change of an existing field bumps
   the protocol major. It moves only in lockstep across both languages.

2. **npm package version** — the `version` in `package.json`. This is the release
   line of the bindings *library* and uses **CalVer** (`YYYY.MINOR.PATCH`),
   matching the cerastream workspace and the CeraUI APT convention. **SemVer
   intent applies within the CalVer string**: a backward-compatible feature is a
   minor/patch (e.g. `2026.6.0` → `2026.6.1`), a breaking change to the *exported
   TypeScript surface* bumps the CalVer minor/major and is called out here.
   Release candidates use a `-rc.N` pre-release suffix and publish to the npm
   `next` dist-tag; stable releases publish to `latest`.

Publishing is tag-driven (`.github/workflows/publish-bindings.yml`): a
`bindings-vYYYY.M.P[-rc.N]` tag builds, tests (incl. the live engine), guards the
tarball, and runs `npm publish --provenance`. When no `NPM_TOKEN` is configured
(the `@ceralive` org is not yet provisioned) the workflow performs a registry
**dry-run** instead — the pipeline stays green and the publish becomes a one-line
change once the org + token land.

## [2026.7.4] — 2026-07-25

One additive field, `SCHEMA_VERSION` `0.8.0` → `0.9.0` in lockstep across the Rust
engine, these bindings and the conformance fixtures. Additive-only within protocol
major `cerastream-ipc/1` (ADR-0002 §4): every prior export is frozen and a consumer
that never sends the field is byte-compatible.

### Added

- **`reloadConfigParamsSchema.audio.meter_device`** (`string | null`, optional) — the
  ALSA capture device the operator selected in the audio-source picker, which the
  engine's ALWAYS-ON idle level meter should prefer. `reload-config` is the carrier
  because it is the only audio-bearing method that works while IDLE (`switch-audio`
  answers `cerastream.state.not_streaming` there), which is exactly when the idle
  meter runs. Echoed verbatim on `reloadConfigResultSchema.applied`.

  **Three wire states, and they are NOT interchangeable:** the key ABSENT leaves the
  engine's current preference untouched (so a delay-only reload never clears it),
  an explicit `null` restores the engine's own delivery-based auto-pick ("Auto" in
  the picker), and a `"hw:CARD=…"` string prefers that card.

  It is a PREFERENCE, not a pin. The engine only moves the named card to the head of
  its candidate list; the delivery-confirmation demotion (a card that holds the ALSA
  handle for 2 s without clocking a sample yields to the next candidate) is unchanged,
  so selecting a powered-off receiver still ends with a working meter rather than a
  permanently dead one. See ADR-0007 §11.

## [2026.7.3] — 2026-07-22

The single sanctioned publish for the device-quality effort, carrying three additive
batches staged in-tree across the effort — Todo 20 (device naming/identity), Todo 21
(the `audio-level` event topic, ADR-0007), and Todo 30 (classified connect-error
codes). All additive within protocol major `cerastream-ipc/1` (ADR-0002 §4); every
prior export stays frozen and every prior consumer stays wire-compatible. This is the
one wire-schema bump: `SCHEMA_VERSION` `0.7.0` → `0.8.0`, in lockstep across the Rust
engine, the TS bindings, and the conformance fixtures. See the per-batch `### Added`
sections below.

## Published in 2026.7.3 — additive `audio-level` event topic (ADR-0007, Todo 21)

Additive-only within protocol major `cerastream-ipc/1` (ADR-0002 §4); pinned
cross-language with the Rust engine and the conformance fixtures. Legacy producers
and all prior consumers stay wire-compatible (a new topic a subscriber that omits it
never receives; every level field is optional).

### Added

- **`audioLevelEventSchema`** (topic `"audio-level"`, the additive 8th `EVENT_TOPICS`
  entry) — the always-on audio level meter (ADR-0007). A real per-channel level from
  the idle `sidecar` or the `streaming` audio leg: `source: { identity?, owner }`,
  `channels`, `rms_db[]`, `peak_db[]` (dBFS, `<= 0`; digital silence is the `floor_db`
  = `-1e6` sentinel). OR an `unavailable: true` + `reason` (`"device_busy" |
  "no_device" | "mode_none" | "handoff"`) marker for a lease handoff gap or a
  degenerate `audio.mode` — never a fabricated silence level. `source.identity` reuses
  Todo 20's `stable_id`. Independent of the preview-scoped `audio-level` WS frame.

## Published in 2026.7.3 — additive `product_name` / `transport` / `stable_id` on `captureDeviceSchema` (Todo 20)

Additive-only within protocol major `cerastream-ipc/1` (ADR-0002 §4); pinned
cross-language with the Rust engine and the conformance fixtures. Legacy producers
and all prior consumers stay wire-compatible (every field is optional + omitted when
absent).

### Added — classified connect-error codes (Todo 30)

- **`CerastreamConnectionError.code`** (`CerastreamConnectErrorCode` ∈
  `absent | refused | unreachable | lost | closed`) + the
  `CERASTREAM_CONNECT_ERROR_CODES` const. Additive: `code` is an optional ctor arg
  (default `"unreachable"`) so existing `new CerastreamConnectionError(msg, cause)`
  sites compile unchanged. Lets CeraUI's start-failure taxonomy distinguish an absent
  socket (engine not up) from a refused/lost/closed connection without string-matching.

### Added

- **`deviceTransportSchema`** (`z.enum(["usb","hdmi","bluetooth","onboard"])`) — how a
  capture device is physically attached. Distinct from `captureDeviceKind`: an
  HDMI-to-USB dongle is `kind: "uvc_h264"` but `transport: "usb"`, while the SoC's
  dedicated HDMI-RX port is `transport: "hdmi"`.
- **`captureDeviceSchema.product_name`** (`z.string().optional()`) — the real product
  name (ALSA card / long card name, or the video display name), de-duplicated with a
  `#N` suffix when two enumerated devices share a raw name (ordered by `stable_id`,
  never by enumeration order). Absent when no name better than the generic
  `display_name` is available; the consumer keeps `display_name` as the fallback.
- **`captureDeviceSchema.transport`** (`deviceTransportSchema.optional()`) — the
  transport tag CeraUI renders beside the product name (`RØDE NT-USB · USB`).
- **`captureDeviceSchema.stable_id`** (`z.string().optional()`) — a reboot-stable
  hardware identity (`usb:<vid>:<pid>[:serial|@port]`, or a `serial:`/`card:`/`port:`
  fallback), distinct from the reorder-fragile `input_id`/`device_path`. A saved
  selection binds to this so a replug/reboot renumber never swaps devices.

## Unreleased — additive `alsa_card_id` on `captureDeviceSchema` + `input_codec` on `activeEncodeSchema`

Additive-only within protocol major `cerastream-ipc/1` (ADR-0002 §4); pinned
cross-language with the Rust engine and the conformance fixtures. Legacy producers
and all `0.4.0` consumers stay wire-compatible (both fields are optional + omitted
when absent).

### Added

- **`captureDeviceSchema.alsa_card_id`** (`z.string().optional()`) — the ALSA card
  id, populated for `media_class: "audio"` devices ONLY (from the GStreamer props
  `alsa.id` / `alsa.card_name` / `api.alsa.card.name`, first non-empty wins).
  Absent on video devices and on legacy producers. Rides both the `list-devices`
  result and the `device` hotplug event. Distinct from `display_name`, which is
  GStreamer's generic `device.display_name()` and whose accuracy as a card name is
  unverified on ALSA monitors (see `docs/adr/schema.md` §6 provenance note).
- **`activeEncodeSchema.input_codec`** (`z.string().optional()`) — the incoming
  PRE-DECODE codec token of the source feeding the encode (`"h264"`/`"h265"`/
  `"mjpeg"`). Populated for a compressed capture (static input-kind mapping) or a
  network leg (RTMP demuxed pad; SRT captured pre-decode via decodebin's
  `autoplug-continue`, never the raw pad). Absent for a raw capture or before a
  network leg's caps resolve. Distinct from `decoder` (the runtime decode *element*
  name); the two coexist. Rides the `status` event's `active_encode`.

## Unreleased — wire-schema `0.3.0-stub`

Additive wire-schema MINOR bump (`SCHEMA_VERSION` `0.2.0-stub` → `0.3.0-stub`),
pinned cross-language with the Rust engine and the conformance fixtures. Fully
backward-compatible within protocol major `cerastream-ipc/1` (ADR-0002 §4).

### Added

- **`switch-audio` method** — the audio mirror of `switch-input`:
  `switchAudioParamsSchema` / `SwitchAudioParams` (`audio_input_id`, optional
  `mode`) + `switchAudioResultSchema` / `SwitchAudioResult` (`active_audio_input`,
  `mode`). Drives the live audio `fallbackswitch`. Additive standalone schema kept
  **out** of the frozen eight-method `V1_METHODS` / `requestSchemas` (like
  `get-capabilities`), so the contract-count guard stays at eight.
- **`switch` event `media_class`** — additive optional field (`"video" | "audio"`).
  `switch-audio` sets it to `"audio"`; legacy video-only emitters omit it.
- **Tier-1 error code `cerastream.audio.device_not_found`** (numeric `-32006`) — a
  **distinct** code for an unknown `switch-audio` audio id, never the video
  `cerastream.device.not_found`. The frozen Tier-1 enum grows from eight to nine
  (additive only).

## [2026.6.0-rc.1] — 2026-06-11

Full IPC client implementation (plan Task 31). The frozen v0.1.0-stub schema is
unchanged; this release adds the **runtime client + transport** behind it and the
**npm publish pipeline**. First publish is a release candidate (`next` dist-tag)
pending the CeraUI cutover (Task 32).

### Added

- **Bun-native IPC client** (`client.ts`): `connect()` opens the control UDS, runs
  the mandatory `hello` handshake, and returns a `CerastreamClient` driving all
  eight v1 methods plus a typed event stream. Each request validates its params
  and result against the frozen Zod contract, so TS and the engine agree over the
  same bytes in both directions.
- **NDJSON/UDS transport** (`transport.ts`, internal): newline framing with the
  1 MiB per-line cap (mirrors the Rust `LinesCodecError::MaxLineLengthExceeded`),
  Bun-native sockets, zero node-gyp/native deps.
- **Auto-reconnect** (`ConnectOptions.autoReconnect`): capped exponential backoff,
  re-handshake, and re-subscribe of the active topic union on a dropped socket
  (ADR-0002 §6).
- **Typed event subscriptions** (`subscribeEvents`): per-topic dispatch over the
  discriminated `eventParamsSchema`; `Subscription.close()` is idempotent.
- **Path/exec helpers** (`paths.ts`): `resolveIpcDir` (override → `CERASTREAM_IPC_DIR`
  → default), `controlSocketPath`, `previewSocketPath`, `getCerastreamExec`.
- **Config helpers** (`config.ts`): `writeCerastreamConfig`, `readCerastreamConfig`,
  `serializeCerastreamConfig`, `migrateCerastreamConfig` — the unified config IS the
  `start` params, so stored profile and wire shape cannot drift.
- **Error classes** (`errors.ts`): `CerastreamRpcError` (numeric + string
  `data.code`), `CerastreamConnectionError`, `CerastreamTimeoutError`.
- **npm publish pipeline**: tag-driven `publish-bindings.yml` (build + test + live
  engine + tarball guard + `npm publish --provenance`, with a dry-run fallback) and
  a `bindings-live` CI job that builds the engine and runs the live E2E.

### Changed

- npm package version moved from the `0.1.0-stub` placeholder to CalVer
  `2026.6.0-rc.1` (see "Versioning" above). `SCHEMA_VERSION` is unchanged — it now
  explicitly denotes the cross-language **wire-schema** version, not the package
  release.

### Removed

- The Task 17 stub-honesty test (`tests/stub-honest.test.ts`). Its sole premise —
  every executable function throws `NotImplementedError` — was deleted when the
  transport landed. It is replaced by `tests/client-helpers.test.ts` (real
  path/config behavior + `connect` failing loud with `CerastreamConnectionError`),
  `tests/client-live.test.ts` (live-engine E2E), and
  `tests/transport-reconnect.test.ts` (reconnect/backoff). `NotImplementedError`
  remains an exported symbol (frozen surface).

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

[2026.6.0-rc.1]: #2026.6.0-rc.1--2026-06-11
[0.1.0-stub]: #010-stub--2026-06-10
