# `@ceralive/cerastream` — Public API Surface (v0.1.0-stub)

Authoritative enumeration of every exported symbol. This is the **frozen public
contract** (ADR-0002 §4): within protocol major `cerastream-ipc/1` the surface is
**additive-only** — new optional fields / schemas / methods are minor, any
removal or semantic change bumps both the protocol major and the npm major.

Derives from [`../../docs/adr/ADR-0002-control-ipc.md`](../../docs/adr/ADR-0002-control-ipc.md)
and the v1 inventory [`../../docs/adr/schema.md`](../../docs/adr/schema.md). This
file is the F1 audit reference.

> **Stub status.** Every Zod schema, type, and constant below is real and frozen.
> Every *function* (`connect` + the path/exec helpers) throws
> `NotImplementedError` until the transport lands in Task 31. The interface
> `CerastreamClient` is the settled method surface.

---

## `constants.ts`

| Export | Kind | Value / Type |
|--------|------|--------------|
| `PROTOCOL_VERSION` | const | `"cerastream-ipc/1"` |
| `SCHEMA_VERSION` | const | `"0.1.0-stub"` |
| `DEFAULT_IPC_DIR` | const | `"/run/cerastream"` |
| `IPC_DIR_ENV` | const | `"CERASTREAM_IPC_DIR"` |
| `CONTROL_SOCKET_NAME` | const | `"control.sock"` |
| `PREVIEW_SOCKET_NAME` | const | `"preview.sock"` |
| `CONTROL_SOCKET_PATH` | const | `"/run/cerastream/control.sock"` |
| `PREVIEW_SOCKET_PATH` | const | `"/run/cerastream/preview.sock"` |
| `MAX_LINE_BYTES` | const | `1048576` (1 MiB per-line framing cap) |
| `CERASTREAM_BIN` | const | `"cerastream"` |
| `DEFAULT_MIN_BITRATE` | const | `300` (kbps) |
| `DEFAULT_MAX_BITRATE` | const | `6000` (kbps) |
| `DEFAULT_SRT_LATENCY` | const | `2000` (ms) |
| `DEFAULT_BALANCER` | const | `"adaptive"` |

## `errors.ts`

| Export | Kind | Notes |
|--------|------|-------|
| `NotImplementedError` | class | Thrown by every stub body; `.name === "NotImplementedError"` |
| `rpcErrorCodeSchema` | Zod enum | Tier 1 string codes (8) |
| `RpcErrorCode` | type | `z.infer<typeof rpcErrorCodeSchema>` |
| `RPC_ERROR_NUMERIC` | const record | `RpcErrorCode → number` (JSON-RPC numeric) |
| `processErrorCodeSchema` | Zod enum | Tier 2 runtime codes (7) — 1:1 with CeraUI `PROCESS_ERROR_CODES` |
| `ProcessErrorCode` | type | `z.infer<typeof processErrorCodeSchema>` |
| `processErrorSourceSchema` | Zod enum | `"srtla" \| "engine"` |
| `ProcessErrorSource` | type | inferred |

## `envelope.ts`

| Export | Kind | Notes |
|--------|------|-------|
| `jsonrpcVersion` | Zod literal | `"2.0"` |
| `requestId` | Zod union | `number \| string` |
| `RequestId` | type | inferred |
| `rpcRequestSchema` / `RpcRequest` | schema + type | client → server request |
| `rpcResponseSchema` / `RpcResponse` | schema + type | success response |
| `rpcErrorSchema` / `RpcError` | schema + type | error response |
| `rpcEventSchema` / `RpcEvent` | schema + type | generic event notification envelope |
| `helloParamsSchema` / `HelloParams` | schema + type | handshake params |
| `helloResultSchema` / `HelloResult` | schema + type | handshake result |

## `types.ts`

| Export | Kind | Notes |
|--------|------|-------|
| `streamStateSchema` / `StreamState` | enum + type | `idle \| starting \| streaming \| stopping` |
| `inputModeSchema` / `InputMode` | enum + type | `manual \| auto` |
| `balancerAlgorithmSchema` / `BalancerAlgorithm` | enum + type | `adaptive \| fixed \| aimd` |
| `mediaClassSchema` / `MediaClass` | enum + type | `video \| audio` |
| `previewTierSchema` / `PreviewTier` | enum + type | `webcodecs \| webrtc` |
| `srtConfigSchema` / `SrtConfig` | schema + type | SRT transport config |
| `bitrateConfigSchema` / `BitrateConfig` | schema + type | bitrate / balancer config |
| `cerastreamConfigSchema` / `CerastreamConfig` | schema + type | **unified engine config** (= `start` params) |
| `PartialCerastreamConfig` | type | `z.input<typeof cerastreamConfigSchema>` |
| `DEFAULT_BITRATE_CONFIG` | const | convenience default |
| `DEFAULT_SRT_LATENCY_MS` | const | convenience default |
| `captureCapSchema` / `CaptureCap` | schema + type | device capability |
| `captureDeviceSchema` / `CaptureDevice` | schema + type | capture device |
| `srtStatsSchema` / `SrtStats` | schema + type | transport stats |

## `messages.ts` — the eight v1 methods

Each method exports `<name>ParamsSchema` + `<name>Params` and
`<name>ResultSchema` + `<name>Result`.

| Method | Params schema | Result schema |
|--------|---------------|---------------|
| `start` | `startParamsSchema` (= `cerastreamConfigSchema`) | `startResultSchema` |
| `stop` | `stopParamsSchema` | `stopResultSchema` |
| `reload-config` | `reloadConfigParamsSchema` | `reloadConfigResultSchema` |
| `set-bitrate` | `setBitrateParamsSchema` | `setBitrateResultSchema` |
| `switch-input` | `switchInputParamsSchema` | `switchInputResultSchema` |
| `list-devices` | `listDevicesParamsSchema` | `listDevicesResultSchema` |
| `subscribe-events` | `subscribeEventsParamsSchema` | `subscribeEventsResultSchema` |
| `preview-session` | `previewSessionParamsSchema` | `previewSessionResultSchema` |

Plus: `eventTopicSchema` / `EventTopic`, `V1_METHODS` (the eight), `V1Method`,
and `requestSchemas` (method → `{ params, result }`, includes `hello`).

## `events.ts` — the seven event payloads

Each topic exports `<name>EventSchema` + `<name>Event`:
`statusEventSchema`, `switchEventSchema`, `deviceEventSchema`,
`bitrateEventSchema`, `srtStatsEventSchema`, `runtimeErrorEventSchema`,
`previewEventSchema`.

Plus: `eventParamsSchema` / `EventParams` (discriminated union of all seven),
`cerastreamEventSchema` / `CerastreamEvent` (full envelope), `EVENT_TOPICS`,
`EventTopicName`, `eventSchemas` (topic → schema).

## `paths.ts` — path/exec helpers (stub: throw `NotImplementedError`)

| Export | Signature |
|--------|-----------|
| `resolveIpcDir` | `(override?: string) => string` |
| `controlSocketPath` | `(dir?: string) => string` |
| `previewSocketPath` | `(dir?: string) => string` |
| `getCerastreamExec` | `(dir?: string) => string` |

(re-exports `DEFAULT_IPC_DIR`, `CONTROL_SOCKET_NAME`, `PREVIEW_SOCKET_NAME`.)

## `client.ts` — IPC client surface

| Export | Kind | Notes |
|--------|------|-------|
| `ConnectOptions` | interface | all fields optional (`connect({})` is valid) |
| `EventHandler` | type | `(event: EventParams) => void` |
| `Subscription` | interface | `{ result, close() }` |
| `CerastreamClient` | interface | the settled method surface (10 members) |
| `connect` | function | `(options?: ConnectOptions) => Promise<CerastreamClient>` — stub, rejects with `NotImplementedError` |

`CerastreamClient` members: `hello` (readonly), `start`, `stop`, `reloadConfig`,
`setBitrate`, `switchInput`, `listDevices`, `subscribeEvents`, `previewSession`,
`close`.
