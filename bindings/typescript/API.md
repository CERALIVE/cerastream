# `@ceralive/cerastream` — Public API Surface (2026.6.0-rc.1)

Authoritative enumeration of every exported symbol. The wire-schema contract is
**additive-only** within protocol major `cerastream-ipc/1` (ADR-0002 §4): new
optional fields / schemas / methods are minor, any removal or semantic change of
an existing wire field bumps the protocol major. The exported TypeScript surface
grows additively across CalVer releases (see [`CHANGELOG.md`](./CHANGELOG.md)
"Versioning — SemVer on top of CalVer").

Derives from [`../../docs/adr/ADR-0002-control-ipc.md`](../../docs/adr/ADR-0002-control-ipc.md)
and the v1 inventory [`../../docs/adr/schema.md`](../../docs/adr/schema.md). This
file is the F1 audit reference.

> **Client implemented (Task 31).** Every Zod schema, type, and constant is real
> and frozen. `connect()` + the path/exec/config helpers are now functional over a
> Bun-native NDJSON/UDS transport; `NotImplementedError` remains exported (frozen
> surface) but no longer guards any path. `CerastreamClient` is the settled method
> surface.

---

## `constants.ts`

| Export                | Kind  | Value / Type                                                 |
| --------------------- | ----- | ------------------------------------------------------------ |
| `PROTOCOL_VERSION`    | const | `"cerastream-ipc/1"`                                         |
| `SCHEMA_VERSION`      | const | `"0.18.0"` (package `2026.9.6`)                              |
| `COMPOSITION_FEATURE` | const | `"composition"` (catalog token; gate on the engine response) |
| `DEFAULT_IPC_DIR`     | const | `"/run/cerastream"`                                          |
| `IPC_DIR_ENV`         | const | `"CERASTREAM_IPC_DIR"`                                       |
| `CONTROL_SOCKET_NAME` | const | `"control.sock"`                                             |
| `PREVIEW_SOCKET_NAME` | const | `"preview.sock"`                                             |
| `CONTROL_SOCKET_PATH` | const | `"/run/cerastream/control.sock"`                             |
| `PREVIEW_SOCKET_PATH` | const | `"/run/cerastream/preview.sock"`                             |
| `MAX_LINE_BYTES`      | const | `1048576` (1 MiB per-line framing cap)                       |
| `CERASTREAM_BIN`      | const | `"cerastream"`                                               |
| `DEFAULT_MIN_BITRATE` | const | `300` (kbps)                                                 |
| `DEFAULT_MAX_BITRATE` | const | `6000` (kbps)                                                |
| `DEFAULT_SRT_LATENCY` | const | `2000` (ms)                                                  |
| `DEFAULT_BALANCER`    | const | `"adaptive"`                                                 |

## `session-switch.ts` (0.18.0, additive)

| Export                                                      | Kind                   | Contract                                         |
| ----------------------------------------------------------- | ---------------------- | ------------------------------------------------ |
| `sessionSwitchTargetKindSchema` / `SessionSwitchTargetKind` | schema / inferred type | `capture` / `synthetic` / `network`              |
| `sessionSwitchTargetSchema` / `SessionSwitchTarget`         | schema / inferred type | `{input_id, kind}`                               |
| `listSwitchTargetsParamsSchema` / `ListSwitchTargetsParams` | schema / inferred type | `{}`                                             |
| `listSwitchTargetsResultSchema` / `ListSwitchTargetsResult` | schema / inferred type | `{session_id?, active_input?, switch_targets[]}` |

`CerastreamClient.listSwitchTargets()` returns `Promise<ListSwitchTargetsResult>`.
`ActiveEncode.switch_targets` is optional; absent is unknown, `[]` is explicit.
Both root exports and `dist/session-switch.js` are generated from this module.

## `errors.ts`

| Export                                | Kind          | Notes                                                                                                                                      |
| ------------------------------------- | ------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `NotImplementedError`                 | class         | Frozen marker (no longer thrown by any path)                                                                                               |
| `CerastreamRpcError`                  | class         | Thrown on a JSON-RPC error response: `.code` (numeric), `.dataCode` (string), `.requestId`, additive `.data`, and typed `.captureCauses()` |
| `CerastreamConnectionError`           | class         | Thrown when the control connection can't be reached / is lost; `.cause`                                                                    |
| `CerastreamTimeoutError`              | class         | Thrown when a request exceeds `requestTimeoutMs`                                                                                           |
| `rpcErrorCodeSchema`                  | Zod enum      | Tier 1 string codes (9; `audio.device_not_found` added with `switch-audio`)                                                                |
| `RpcErrorCode`                        | type          | `z.infer<typeof rpcErrorCodeSchema>`                                                                                                       |
| `RPC_ERROR_NUMERIC`                   | const record  | `RpcErrorCode → number` (JSON-RPC numeric)                                                                                                 |
| `processErrorCodeSchema`              | Zod enum      | Tier 2 runtime codes (7) — 1:1 with CeraUI `PROCESS_ERROR_CODES`                                                                           |
| `ProcessErrorCode`                    | type          | `z.infer<typeof processErrorCodeSchema>`                                                                                                   |
| `captureCauseSchema` / `CaptureCause` | schema + type | Capture refusal detail, including `composition-unsupported` and `secondary-unavailable`                                                    |
| `processErrorSourceSchema`            | Zod enum      | `"srtla" \| "engine"`                                                                                                                      |
| `ProcessErrorSource`                  | type          | inferred                                                                                                                                   |

## `envelope.ts`

| Export                              | Kind          | Notes                               |
| ----------------------------------- | ------------- | ----------------------------------- |
| `jsonrpcVersion`                    | Zod literal   | `"2.0"`                             |
| `requestId`                         | Zod union     | `number \| string`                  |
| `RequestId`                         | type          | inferred                            |
| `rpcRequestSchema` / `RpcRequest`   | schema + type | client → server request             |
| `rpcResponseSchema` / `RpcResponse` | schema + type | success response                    |
| `rpcErrorSchema` / `RpcError`       | schema + type | error response                      |
| `rpcEventSchema` / `RpcEvent`       | schema + type | generic event notification envelope |
| `helloParamsSchema` / `HelloParams` | schema + type | handshake params                    |
| `helloResultSchema` / `HelloResult` | schema + type | handshake result                    |

## `types.ts`

| Export                                          | Kind          | Notes                                        |
| ----------------------------------------------- | ------------- | -------------------------------------------- |
| `streamStateSchema` / `StreamState`             | enum + type   | `idle \| starting \| streaming \| stopping`  |
| `inputModeSchema` / `InputMode`                 | enum + type   | `manual \| auto`                             |
| `balancerAlgorithmSchema` / `BalancerAlgorithm` | enum + type   | `adaptive \| fixed \| aimd`                  |
| `mediaClassSchema` / `MediaClass`               | enum + type   | `video \| audio`                             |
| `previewTierSchema` / `PreviewTier`             | enum + type   | `webcodecs \| webrtc`                        |
| `srtConfigSchema` / `SrtConfig`                 | schema + type | SRT transport config                         |
| `bitrateConfigSchema` / `BitrateConfig`         | schema + type | bitrate / balancer config                    |
| `compositionLayoutSchema` / `CompositionLayout` | enum + type   | Six exact `rgacompositor` PiP/PbP enum nicks |
| `compositionConfigSchema` / `CompositionConfig` | schema + type | `{ secondary_input_id, layout, alpha? }`     |
| `cerastreamConfigSchema` / `CerastreamConfig`   | schema + type | **unified engine config** (= `start` params) |
| `PartialCerastreamConfig`                       | type          | `z.input<typeof cerastreamConfigSchema>`     |
| `DEFAULT_BITRATE_CONFIG`                        | const         | convenience default                          |
| `DEFAULT_SRT_LATENCY_MS`                        | const         | convenience default                          |
| `captureCapSchema` / `CaptureCap`               | schema + type | device capability                            |
| `captureDeviceSchema` / `CaptureDevice`         | schema + type | capture device                               |
| `configChangePhaseSchema` / `ConfigChangePhase` | schema + type | `change-config` transaction phase            |
| `srtStatsSchema` / `SrtStats`                   | schema + type | transport stats                              |

## `messages.ts` — the eight v1 methods (plus the additive ones)

Each method exports `<name>ParamsSchema` + `<name>Params` and
`<name>ResultSchema` + `<name>Result`.

| Method             | Params schema                                    | Result schema                 |
| ------------------ | ------------------------------------------------ | ----------------------------- |
| `start`            | `startParamsSchema` (= `cerastreamConfigSchema`) | `startResultSchema`           |
| `stop`             | `stopParamsSchema`                               | `stopResultSchema`            |
| `reload-config`    | `reloadConfigParamsSchema`                       | `reloadConfigResultSchema`    |
| `set-bitrate`      | `setBitrateParamsSchema`                         | `setBitrateResultSchema`      |
| `request-keyframe` | `requestKeyframeParamsSchema`                    | `requestKeyframeResultSchema` |
| `switch-input`     | `switchInputParamsSchema`                        | `switchInputResultSchema`     |
| `list-devices`     | `listDevicesParamsSchema`                        | `listDevicesResultSchema`     |
| `subscribe-events` | `subscribeEventsParamsSchema`                    | `subscribeEventsResultSchema` |
| `preview-session`  | `previewSessionParamsSchema`                     | `previewSessionResultSchema`  |

Plus: `eventTopicSchema` / `EventTopic`, `V1_METHODS` (the eight), `V1Method`,
and `requestSchemas` (method → `{ params, result }`, includes `hello`).

Additive (outside the frozen eight, like `get-capabilities`):
`switchAudioParamsSchema` / `SwitchAudioParams` + `switchAudioResultSchema` /
`SwitchAudioResult` for the `switch-audio` method (drives the live audio
`fallbackswitch`). Deliberately kept out of `V1_METHODS` / `requestSchemas`.

`requestKeyframeParamsSchema` / `RequestKeyframeParams` and
`requestKeyframeResultSchema` / `RequestKeyframeResult` describe the additive
`request-keyframe` method. `client.requestKeyframe()` sends the empty params object.
The engine delivers the all-headers upstream force-key-unit event into the running
encoder's src pad. The result preserves both `applied:true` (event accepted) and
`applied:false` (event refused); acceptance does not synchronously guarantee IDR
production. Passthrough still returns a `passthrough-restart-required` RPC error.

`edidProfileSchema` / `EdidProfile`, `edidSettleOutcomeSchema` /
`EdidSettleOutcome`, `setEdidProfileParamsSchema` / `SetEdidProfileParams` and
`setEdidProfileResultSchema` / `SetEdidProfileResult` describe the additive
`hdmirx.setEdidProfile` method, driven by `client.setEdidProfile()`. The result's
`devices[]` is the `list-devices` projection re-read AFTER the link settles, so it
is never the pre-switch mode list; `applied` is `z.literal(true)` because every
non-applied attempt is an RPC error instead. Also kept out of `V1_METHODS`.

Also additive: `changeConfigParamsSchema` / `ChangeConfigParams` +
`changeConfigResultSchema` / `ChangeConfigResult` for `change-config`, the
transactional live reconfigure (Todo 9), plus the `REASON_TEARDOWN_TIMEOUT`
`reason` token. Params are a DELTA of `startParamsSchema` — an absent field keeps
the live value and an empty delta is refused. Its optional `composition` field
reuses `compositionConfigSchema`; on an active composition it is applied without
a pipeline rebuild. Likewise kept out of `V1_METHODS`.

## `events.ts` — the nine event payloads

Each topic exports `<name>EventSchema` + `<name>Event`:
`statusEventSchema`, `switchEventSchema`, `deviceEventSchema`,
`bitrateEventSchema`, `srtStatsEventSchema`, `runtimeErrorEventSchema`,
`previewEventSchema`, `audioLevelEventSchema`, `configChangeEventSchema`.

Plus: `eventParamsSchema` / `EventParams` (discriminated union of all nine),
`cerastreamEventSchema` / `CerastreamEvent` (full envelope), `EVENT_TOPICS`,
`EventTopicName`, `eventSchemas` (topic → schema).

`switchEventSchema` carries an additive optional `media_class` (`"video" |
"audio"`); `switch-audio` sets it to `"audio"`, legacy video-only emitters omit it.

`audioLevelEventSchema` (additive, Todo 21) is the always-on audio meter
(ADR-0007): a real per-channel level from the idle `sidecar` or the `streaming`
audio leg, or `unavailable: true` + `reason` — never a fabricated level. Distinct
from the preview-scoped `audio-level` WebSocket frame.

`configChangeEventSchema` (additive, Todo 9) reports one `change-config`
transaction: exactly one `applying` at entry, then exactly ONE terminal phase for
the same `attempt_id` (which the RPC result also echoes). A terminal phase is
published only after the outcome gate resolved, so `applied` means "PLAYING **and**
frames actually advancing", never merely "PLAYING".

## `paths.ts` — path/exec helpers

| Export              | Signature                       | Notes                                                        |
| ------------------- | ------------------------------- | ------------------------------------------------------------ |
| `resolveIpcDir`     | `(override?: string) => string` | override → `CERASTREAM_IPC_DIR` → `/run/cerastream`          |
| `controlSocketPath` | `(dir?: string) => string`      | `<ipcDir>/control.sock`                                      |
| `previewSocketPath` | `(dir?: string) => string`      | `<ipcDir>/preview.sock`                                      |
| `getCerastreamExec` | `(execPath?: string) => string` | file → dir+bin → `which` → `/usr/bin/cerastream` → bare name |

(re-exports `DEFAULT_IPC_DIR`, `CONTROL_SOCKET_NAME`, `PREVIEW_SOCKET_NAME`.)

## `config.ts` — persisted-config helpers

The unified engine config IS the `start` params, so a written config is exactly
what `client.start()` accepts.

| Export                      | Signature                              | Notes                                                     |
| --------------------------- | -------------------------------------- | --------------------------------------------------------- |
| `DEFAULT_CONFIG_PATH`       | const                                  | `/var/lib/cerastream/config.json`                         |
| `serializeCerastreamConfig` | `(config) => string`                   | validate + canonical JSON                                 |
| `writeCerastreamConfig`     | `(config, path?) => string`            | validate + write; returns path                            |
| `readCerastreamConfig`      | `(path?) => CerastreamConfig`          | read + validate                                           |
| `migrateCerastreamConfig`   | `(input: unknown) => CerastreamConfig` | fill omitted bitrate/srt/balancer defaults, then validate |

## `client.ts` — IPC client surface

| Export             | Kind      | Notes                                                                                                                                                       |
| ------------------ | --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ConnectOptions`   | interface | all fields optional (`connect({})` is valid): `socketPath`, `client`, `requestTimeoutMs`, `autoReconnect`, `reconnectInitialDelayMs`, `reconnectMaxDelayMs` |
| `EventHandler`     | type      | `(event: EventParams) => void`                                                                                                                              |
| `Subscription`     | interface | `{ result, close() }`                                                                                                                                       |
| `CerastreamClient` | interface | the settled method surface                                                                                                                                  |
| `connect`          | function  | `(options?: ConnectOptions) => Promise<CerastreamClient>` — opens the UDS, runs `hello`, returns a live client                                              |

`CerastreamClient` members: `hello` (readonly), `start`, `stop`, `reloadConfig`,
`setBitrate`, `requestKeyframe`, `setEdidProfile`, `switchInput`, `listDevices`,
`getCapabilities`, `changeConfig`, `subscribeEvents`, `previewSession`, `close`.
