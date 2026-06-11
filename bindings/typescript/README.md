# @ceralive/cerastream (TypeScript bindings)

Type-safe control-IPC **schema + client surface** for the cerastream Rust
streaming engine. This package is the **public contract** (ADR-0002 Decision 13):
a CI-published npm package — **not** a sibling `link:` dep — consumable by Bun with
zero native dependencies.

- JSON-RPC 2.0 envelope + `hello` handshake schemas
- The eight v1 control methods (params + result Zod schemas + inferred types)
- The seven server-push event payloads (discriminated union)
- Two-tier error codes (Tier 1 RPC + Tier 2 runtime, 1:1 with CeraUI)
- A unified engine config schema (= `start` params)
- A `CerastreamClient` interface + `connect()` factory (Bun-native UDS transport)

> **Schema + client.** The Zod schemas, types, and constants are the **frozen**
> wire contract; `connect()` drives that contract over a Bun-native NDJSON/UDS
> transport (no native deps). The schema shape is unchanged from the v0.1.0-stub
> freeze — this release adds the runtime client behind it (plan Task 31).

See [`API.md`](./API.md) for the full exported surface, ADR-0002
([`../../docs/adr/ADR-0002-control-ipc.md`](../../docs/adr/ADR-0002-control-ipc.md))
for the protocol decision, and `schema.md`
([`../../docs/adr/schema.md`](../../docs/adr/schema.md)) for the v1 message
inventory.

## Install / develop

```bash
bun install
bun run typecheck   # tsc --noEmit
bun test            # schema round-trip + stub-honesty + count + skew guards
bun run build       # emit dist/
```

## Usage (schema today, client after Task 31)

The schemas are usable now — validate any control message on either side of the
wire:

```ts
import { startParamsSchema, eventParamsSchema } from "@ceralive/cerastream";

const params = startParamsSchema.parse({
  pipeline: "h264_camlink_1080p",
  srt: { host: "relay.example.com", port: 8890, latency_ms: 2000 },
  bitrate: { min_bitrate: 500, max_bitrate: 6000 }, // balancer defaults to "adaptive"
});

const event = eventParamsSchema.parse(incomingNotification.params); // typed by `type`
```

Drive the engine through the control plane:

```ts
import { connect } from "@ceralive/cerastream";

const client = await connect({ autoReconnect: true }); // hello handshake runs here
console.log(client.hello.engine_version);

const sub = await client.subscribeEvents({ topics: ["status", "bitrate"] }, (ev) => {
  if (ev.type === "bitrate") console.log("bitrate", ev.current_bitrate);
});

await client.start({
  pipeline: "h264_camlink_1080p",
  srt: { host: "relay.example.com", port: 8890, latency_ms: 2000 },
  bitrate: { min_bitrate: 500, max_bitrate: 6000 },
});
await client.setBitrate({ max_bitrate: 4500 });
await client.switchInput({ input_id: "video0" });
await client.stop();

sub.close();
await client.close(); // closes the connection; never respawns the engine (ADR-0005)
```

`connect()` honors `socketPath` (default: the resolved `/run/cerastream/control.sock`),
`requestTimeoutMs`, and `autoReconnect` (capped backoff + re-handshake + re-subscribe).
The engine is a systemd-owned service — the client connects, it never spawns it.

## Versioning — SemVer on top of CalVer

Two version axes, kept separate: the **wire-schema version** (`PROTOCOL_VERSION` +
`SCHEMA_VERSION`) is pinned cross-language with the Rust engine and is additive-only
within `cerastream-ipc/1`; the **npm package version** (`package.json`) is CalVer
(`YYYY.MINOR.PATCH`) for the library release line, with SemVer intent applied to the
exported TypeScript surface. Release candidates use `-rc.N` (npm `next` dist-tag).
Full policy + the tag-driven publish pipeline: [`CHANGELOG.md`](./CHANGELOG.md).
