# ADR-0002: Control-IPC Wire Format

## Status

`accepted`

> Second load-bearing decision for the cerastream engine. The bindings stub
> (Task 17), the IPC server (Task 22), the bindings implementation (Task 31), and
> the CeraUI backend cutover (Task 32) all derive from this record. The concrete
> v1 message inventory lives in [`schema.md`](./schema.md).

> **Consumer:** CeraUI owns [its TypeScript client](https://github.com/CERALIVE/CeraUI/tree/main/packages/cerastream) and Zod mirror.

## Context

cerastream is the new Rust streaming engine that replaces the C `ceracoder`
binary. It is a long-running `systemd` service (`cerastream.service`). CeraUI's
backend — a TypeScript server running on the **Bun** runtime — must drive it:
start/stop the stream, hot-reload config, adjust bitrate, switch inputs,
enumerate capture devices, subscribe to live status/error telemetry, and manage
a local video preview.

Today CeraUI controls `ceracoder` through three fragile, out-of-band channels:

1. **Process spawn + argv** — CeraUI `Bun.spawn`s `ceracoder`; configuration is
   passed as a config file + CLI flags. (`StreamingBackend.start/buildRunArgs`.)
2. **`SIGHUP`** — config hot-reload is a Unix signal that makes `ceracoder`
   re-read its config file. (`StreamingBackend.reloadConfig` →
   `killall -HUP ceracoder`.)
3. **stderr regex scraping** — the only error signal `ceracoder` emits is
   free-form stderr text, which CeraUI pattern-matches into user notifications.
   That table is CeraUI's `PROCESS_ERROR_CODES` / `PROCESS_ERROR_PATTERNS`
   (marked *TRANSITIONAL — superseded by cerastream structured IPC*).

This is brittle: argv cannot carry runtime commands, `SIGHUP` cannot return a
result or report failure, and stderr scraping breaks whenever a log string
changes. cerastream also introduces capabilities `ceracoder` never had —
multi-input switching, `GstDeviceMonitor` device enumeration, and a local
preview (per ADR-0001 / the Task 2 PoC) — none of which fit a signal-and-argv
model.

We need **one structured, bidirectional control channel** with: synchronous
request/response, asynchronous server-push events, a path for binary video
preview frames, a **versioned schema shippable as an npm package**, and — the
hard constraint — it must be consumable by **Bun with zero native/node-gyp
dependencies** (Decision: the engine bindings are a CI-published public npm
package `@ceralive/cerastream`, **not** a sibling `link:`, per Decision 13).

> **Superseded 2026-12:** `SCHEMA_VERSION` in `crates/cerastream-ipc` and
> `docs/adr/schema.md` are the source of truth. No npm package is published.
> Changes within a protocol major remain additive only.

The schema is a **public contract** (Decision 13): it must not leak Rust
internals — payloads are domain-level (device paths, bitrate in kbps, input
ids), never serde-shaped engine types.

### Constraints driving the choice

- **Bun-native, no native deps.** Rules out anything needing a compiled addon or
  an external codegen toolchain in the consumer build.
- **Request/response + server-push + binary preview.** One transport must carry
  all three (or compose cleanly with a sibling binary channel).
- **Versioned, npm-shippable, Zod-first schema.** Continue the existing bindings
  convention (`ceracoder/bindings/typescript/src/types.ts` is Zod-first: `z.object`,
  `z.enum`, `z.infer`). The contract ships as pure-JS + Zod validators.
- **Headless SBC.** The Jetson-class device image has no desktop session bus.
- **Single restart authority.** Per ADR-0005, `systemd` owns process restart;
  CeraUI is *observe-and-notify only*. The IPC must not assume the client owns
  the engine's process lifecycle.

## Decision

**Use JSON-RPC 2.0, newline-delimited (NDJSON), over a Unix domain socket** for
the control plane, with a **separate loopback WebSocket** for preview frames.

A focused candidate review (recorded under *Alternatives Considered*) ranked
four transports against the constraints above. JSON-RPC 2.0 / UDS was the only
candidate that satisfied every one without a native dependency or an external
codegen step.

The decision has six load-bearing parts.

### 1. Wire format + framing

- **Transport:** a `SOCK_STREAM` Unix domain socket (`AF_UNIX`). Bun connects via
  `Bun.connect({ unix })`; the Rust server listens via `tokio::net::UnixListener`.
  Neither side needs a native addon.
- **Protocol:** JSON-RPC 2.0 (requests with `id`, responses, and `id`-less
  notifications for server push).
- **Framing:** newline-delimited — exactly one compact UTF-8 JSON value per `\n`.
  Compact JSON never contains a literal newline, so a reader splits on `\n`
  (`tokio_util::codec::LinesCodec` in Rust; buffer-split in Bun). A per-line cap of
  **1 MiB** bounds memory. Two failure modes are distinguished:
  - an **oversized** line (> 1 MiB before a `\n`) is a **fatal framing error** that
    closes the connection — the only way to bound memory against a non-framing peer;
  - a **within-cap line that is not valid JSON-RPC** is **recoverable**: the server
    answers with a `-32700` parse error (`error.data.code:
    "cerastream.protocol.parse_error"`, `id: null`) and the connection **stays
    open**. A single malformed line must not drop a healthy subscriber.
- **No binary on the control socket.** The control channel stays pure text;
  binary preview frames travel on their own socket (part 5).

### 2. Message envelope

Standard JSON-RPC 2.0, no custom top-level fields:

```jsonc
// request  (client → server)
{ "jsonrpc": "2.0", "id": 7, "method": "set-bitrate", "params": { "max_bitrate": 6000 } }
// success response (server → client)
{ "jsonrpc": "2.0", "id": 7, "result": { "applied": { "max_bitrate": 6000 } } }
// error response (server → client)
{ "jsonrpc": "2.0", "id": 7, "error": { "code": -32001, "message": "...", "data": { "code": "cerastream.bitrate.out_of_range" } } }
// event  (server → client, no id)
{ "jsonrpc": "2.0", "method": "event", "params": { "type": "status", "seq": 42, "streaming": true } }
```

The first call on every connection is a mandatory `hello` handshake (part 4).
Server-push events are delivered as `method: "event"` notifications after the
client calls `subscribe-events`. Each event carries a per-type monotonic `seq`
(mirroring CeraUI's existing broadcast-event `seq` convention).

### 3. Socket path + permissions

| Socket | Path | Purpose |
|--------|------|---------|
| control | `/run/cerastream/control.sock` | JSON-RPC 2.0 control plane |
| preview | `127.0.0.1:9997` by default | preview WebSocket (part 5) |

- `systemd` creates the directory via `RuntimeDirectory=cerastream` →
  `/run/cerastream`, mode `0750`, owner `root:root` in the packaged unit.
- `CERASTREAM_IPC_DIR` overrides the control socket directory for tests/dev.
  Its permissions do not govern the loopback TCP listener.

### 4. Versioning rule

- **Protocol major in the handshake.** The first request on a connection is
  `hello` with `{ "protocol": "cerastream-ipc/1", "client": "<name/version>" }`.
  The server replies with the protocol it speaks and its schema version. A client
  presenting an unsupported major is rejected with
  `cerastream.protocol.unsupported_version` and the connection closes.

> **Superseded 2026-12:** `SCHEMA_VERSION` in `crates/cerastream-ipc` and
> `docs/adr/schema.md` are the source of truth. No npm package is published.
> Changes within a protocol major remain additive only.

- **npm semver tracks the schema.** The `@ceralive/cerastream` package version is
  the schema's source of truth. Within a protocol major the schema is
  **additive-only**: new optional fields, new methods, and new event types are
  minor/patch and never break an older client. Any removal or semantic change of
  an existing field bumps **both** the protocol major (`cerastream-ipc/2`) and the
  npm major.
- Existing exports are **frozen** the moment Task 17 publishes the stub; new
  surface is added additively (same discipline already applied to the srtla
  bindings telemetry module).

### 5. Preview delivery through CeraUI

CeraUI authenticates `/preview` and connects to the engine's loopback
WebSocket for WebCodecs, MSE and WebRTC signaling. See [preview](../PREVIEW.md).
The original design below was superseded. The engine never binds `preview.sock`.

<details>
<summary>Historical proposal, not implemented</summary>

**Decision: cerastream does NOT serve a browser-facing socket. CeraUI bridges
the preview UDS to the browser WebSocket.**

- For the **device/LAN tier** (Decision 12: WebCodecs-over-WebSocket), cerastream
  writes encoded preview frames to `/run/cerastream/preview.sock` as
  length-prefixed binary records (4-byte big-endian length + a 1-byte frame-type
  tag + an 8-byte µs presentation timestamp + codec payload; the first record of a
  session is the WebCodecs decoder `description`). The session is opened/closed
  over the control channel with `preview-session`; the binary connection begins
  with a single newline-delimited `{ "session_id": "…" }` attach line, then
  streams pure binary.
- CeraUI's Bun backend — which **already** terminates the authenticated,
  token-guarded browser WebSocket and owns the device control plane — reads those
  records over `Bun.connect({ unix })` and relays them to browser clients via
  `Bun.serve({ websocket })` (binary frames + `drain` backpressure). Bun supports
  this bridge natively, no addon.
- For the **remote tier** (Decision 12: WebRTC attach-on-demand), `preview-session`
  carries SDP/ICE signaling; cerastream's `webrtcbin` owns the media path
  directly. The v1 binary bridge covers only the WebCodecs tier; the WebRTC media
  path is a seam, not v1 frame plumbing.

**Rationale.** Authentication, the kiosk loopback token, and session lifecycle
already live in CeraUI; making cerastream serve browsers would duplicate all of
it and force TLS/auth into a headless engine. Keeping cerastream headless (it
emits frames to a local root-owned socket and knows nothing about browser
sessions) preserves the single-control-plane architecture and keeps the engine's
public surface small. The cost — one relay hop through Bun — is negligible for a
local preview and is the same process that already fans out every other device
event.

</details>

### 6. Reconnect semantics

- cerastream is the persistent `systemd` service; **`systemd` is the sole restart
  authority** (ADR-0005). The CeraUI client is observe-and-notify: on a dropped
  control socket it reconnects with capped exponential backoff, re-runs `hello`,
  and **re-issues `subscribe-events`**. It **must never respawn** the engine
  (that would re-introduce the dual-restart race ADR-0005 eliminated).
- Subscriptions are **per-connection** — the server holds no durable client
  state, so a reconnect is a clean re-subscribe, not a resume.
- Every request carries an `id`; the client correlates responses and applies a
  per-request timeout. Commands are defined to be idempotent where the underlying
  operation allows it (e.g. `stop` while already stopped succeeds).

Scoped Start is the exception to transparent reconnect: negotiate
`attempt-scoped-start`, prepare, and submit on one physical connection.
The server watches for EOF during Prepare and scoped Start. It keeps dispatch
serial, buffering at most 64 pipelined lines and 1 MiB plus the framing byte
while waiting. Overflow closes the connection. Closure revokes this socket's
reservations and signals cancellation before commit, not after it.

A `switch-input` that waits for a test picture to start is the other exception to serial
dispatch. The server serves the next request on that connection meanwhile, so a newer choice
or a Stop is not held for the picture's two-second limit.
Continue cleanup on a separately handshaked socket with `cancel-start` for
that attempt only. Device-wide `stop` is an explicit operator action, never
an automatic fallback for an ambiguous Start. A Cancel receipt covers its
target, not current device liveness.

With [`prepare-start-fence`](schema.md#prepare-fence), the existing capability
reply gives the connection a handle before Prepare. Keep Prepare owned by
the connection, unlike a graph-changing job. A fresh handshaked socket can
invalidate that handle and its pending reservation without the attempt ID.
This does not cancel a Start that already consumed the reservation.

Once admitted, graph-changing jobs outlive their reply waiters; a failed or
blocked socket write cannot abandon a native graph. Shutdown seals job
admission (including requests still validating on already-accepted sockets)
before draining owners and tearing down the runtime. See
[the wire contract](schema.md#0250--attempt-scoped-start-and-cancel).

### What this replaces

| Legacy mechanism | Replacement |
|------------------|-------------|
| `SIGHUP` config reload | `reload-config` request (see *SIGHUP Disposition*) |
| stderr regex scraping | typed runtime `error` events via `subscribe-events`, whose codes map 1:1 onto CeraUI's `PROCESS_ERROR_CODES` (see *Error-Code Namespace*) |
| argv-only control | `start` / `set-bitrate` / `switch-input` requests |

`SIGTERM` is **not** replaced: it remains the process-stop signal owned by
`systemd`. The IPC `stop` request stops the *streaming pipeline*, not the OS
process.

## Error-Code Namespace

Two tiers, coordinated with CeraUI's Task 7 error table.

**Tier 1 — synchronous RPC errors** (a request is rejected). JSON-RPC numeric
`error.code` (reserved `-32700…-32600` for protocol errors; the application range
`-32000…-32099` for engine errors) **plus** a stable string `error.data.code`
namespaced `cerastream.<domain>.<reason>`. The **eight application** codes are the
frozen `@ceraui/cerastream` `rpcErrorCodeSchema` enum:
`cerastream.protocol.unsupported_version`, `cerastream.params.invalid`,
`cerastream.state.not_streaming`, `cerastream.state.already_streaming`,
`cerastream.device.not_found`, `cerastream.bitrate.out_of_range`,
`cerastream.preview.unsupported_tier`, `cerastream.internal`.

Separately, three **protocol-tier** codes live in the JSON-RPC **reserved** numeric
range and carry a descriptive `error.data.code` string that is *not* a member of the
frozen application enum (the envelope's `error.data.code` is any string). They
describe framing/handshake faults, not domain failures, so they stay out of the
application contract: `cerastream.protocol.parse_error` (`-32700`, a within-cap
non-JSON line; connection survives), `cerastream.protocol.handshake_required`
(`-32600`, a non-`hello` first call), and `cerastream.protocol.method_not_found`
(`-32601`, an unknown method). Adding one of these never bumps the protocol major.

**Tier 2 — asynchronous runtime error events** (delivered via
`subscribe-events`, replacing stderr scraping). These map **1:1** onto the seven
codes in CeraUI's `PROCESS_ERROR_CODES` table, so Task 32 becomes a table swap
(map a typed wire `code` → the existing `{ code, message }` row) rather than a
rewrite — exactly as that file's *TRANSITIONAL* header anticipates:

| cerastream runtime `error` event `code` | CeraUI `PROCESS_ERROR_CODES` value | source |
|------------------------------------------|-------------------------------------|--------|
| `srtla_initial_connect_failed` | `srtla_initial_connect_failed` | srtla |
| `srtla_no_connections` | `srtla_no_connections` | srtla |
| `capture_audio_error` | `capture_audio_error` | engine |
| `capture_video_error` | `capture_video_error` | engine |
| `pipeline_stall` | `pipeline_stall` | engine |
| `srt_connect_failed` | `srt_connect_failed` | engine |
| `srt_connection_lost` | `srt_connection_lost` | engine |

The `srt_connect_failed` / `srt_connection_lost` events carry an optional
`reason` field (structured, replacing the `Failed to establish an SRT
connection: <reason>.` stderr regex), and the `suppressIfSrtlaNotified` dedupe
stays a **client** policy — the engine reports facts, CeraUI decides what to show.
The full code tables live in [`schema.md`](./schema.md).

## SIGHUP Disposition

Config reload becomes the `reload-config` IPC request (synchronous, returns the
applied config or a typed error — neither of which `SIGHUP` could do).

**Decision: cerastream v1 ships a transitional `SIGHUP` → `reload-config` shim,
kept for exactly one release cycle.**

- On `SIGHUP`, cerastream runs the **same** internal reload path `reload-config`
  invokes (re-read config, apply, emit a `config` event). It is a thin alias, not
  a second code path.
- **Why keep it at all:** de-risk the cutover. During the window where an older
  CeraUI (or an operator's `kill -HUP`) might still signal the engine, the shim
  guarantees reload never silently no-ops. It costs one signal handler.
- **Removal trigger (all three must hold):**
  1. the boot-parity gate is green (`boot-parity.sh` passes),
  2. `ceracoder` is removed from the image-build `REPOS`, and
  3. the CeraUI backend (Task 32) is confirmed on the `reload-config` IPC path
     with no remaining `SIGHUP` call site.
- When all three hold, the shim is dropped in the **next** cerastream release.
  After removal, `SIGHUP` reverts to its default disposition (terminate) and
  config reload is IPC-only.

`SIGTERM` (graceful process stop, `systemd`-owned) and `SIGKILL` are unaffected
by this ADR and remain the process-lifecycle signals.

## Consequences

**Benefits**

- One structured, bidirectional, versioned control channel replaces argv +
  `SIGHUP` + stderr scraping. Commands return results and typed errors.
- Zero native deps on the consumer: Bun talks UDS + NDJSON natively; the schema
  is mirrored in Zod in CeraUI `packages/cerastream`.
- Typed runtime error events delete the stderr regex table — Task 32 is a table
  swap, and a log-string change can never again break error reporting.
- The engine stays headless and small: no browser-facing surface, no auth/TLS in
  Rust; CeraUI remains the single control plane and preview bridge.
- New cerastream capabilities (multi-input, device enumeration, preview) get
  first-class commands instead of being wedged into a signal-and-argv model.

**Costs / follow-on work**

- The client must track pending requests by `id` and implement reconnect/backoff
  + re-subscribe (standard JSON-RPC client work; specified in part 6).
- One control socket to provision and a separate loopback port for preview.
- A transitional `SIGHUP` shim to carry and later remove (see disposition).
- The legacy preview descriptor remains part of the v1 schema.

## Alternatives Considered

Candidate review against the constraints (Bun-native / no native deps;
request-response + server-push + binary preview; versioned npm-shippable
Zod-first schema; headless SBC).

| Alternative | Why not chosen |
|-------------|----------------|
| **Plain NDJSON over UDS** (no JSON-RPC envelope) | Same Bun/Rust ergonomics, but it is a *format, not a protocol*: the app must reinvent request/response correlation, an error model, and the server-push vs response distinction. JSON-RPC 2.0 gives all three for free with a stable, decade-old spec. Net technical debt for no gain. |
| **gRPC** (`@grpc/grpc-js` + `tonic`) | `grpc-js` is pure-JS, but Bun's HTTP/2 has known flow-control bugs (oven-sh/bun #30342, #26915) that hang on payloads >65 KiB — disqualifying for a binary preview stream — and Bun has had gRPC-server regressions. Worse, `.proto` + `protoc` codegen is a build-time native toolchain that **conflicts with the Zod-first pure-JS schema** (Decision 13). The Bun-consumption requirement is the explicit bar this fails. |
| **D-Bus** (`zbus` + a pure-JS client) | Requires an external `dbus-daemon`; the headless device image has no desktop session bus and the system bus means root + policy files. It is system-integration IPC (systemd, NetworkManager), heavyweight and operationally wrong for a single private daemon's control plane. |
| **JSON-RPC 2.0 / UDS (chosen)** | Bun connects to UDS natively (`Bun.connect({ unix })`); Rust serves it with `tokio::net::UnixListener` + `serde_json`. Carries request/response (`id`) and server-push (notifications). Preview uses a separate WebSocket. Schema is plain JSON → pure-JS + Zod npm package, no codegen, no daemon, no native addon. Only candidate that meets every constraint. |

---

_Derives from: ADR-0001 (cerastream engine architecture, Task 9) and the Task 2
PoC (dynamic pipeline graph, `fallbackswitch` source switching, `GstDeviceMonitor`
enumeration). Coordinates with ADR-0005 (device supervision: `systemd` is the
sole restart authority) and CeraUI's transitional `PROCESS_ERROR_CODES` table.
v1 message inventory: [`schema.md`](./schema.md)._
