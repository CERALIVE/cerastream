# ADR-0002 Addendum (Task 27): Preview is served directly over WebSocket

## Status

`accepted` — amends [ADR-0002](./ADR-0002-control-ipc.md) §5 ("Preview delivery").

## What changes

ADR-0002 §5 originally specified that **CeraUI bridges** the engine's preview
Unix-domain socket to the browser WebSocket. Task 27 supersedes that for the
WebCodecs (device/LAN) and MSE tiers:

> **cerastream serves the preview WebSocket directly.** The engine binds a
> loopback WebSocket endpoint and streams encoded preview media to the browser
> without a CeraUI relay hop.

The control-plane handshake is unchanged: a session is still opened/closed with
the `preview-session` JSON-RPC method on the control socket. Only the **media
path** moves — from "UDS → CeraUI relay → WS" to "engine WS directly".

The **WebRTC remote tier remains out of scope** (Task 30 owns it); this addendum
covers only the WebCodecs and MSE fallback tiers.

## Why

- **One hop fewer.** The browser already speaks WebSocket; relaying every preview
  frame through Bun added a copy and a backpressure boundary for no decode
  benefit on the LAN tier.
- **No second framing.** Serving WS directly removes the length-prefixed UDS
  record format; the engine emits exactly what the browser consumes.
- **Boundary is preserved.** The endpoint binds loopback/LAN only. Authentication
  and the kiosk token stay CeraUI's responsibility at the network boundary; the
  engine still holds no user/session/auth state and exposes no public surface
  beyond the local WS.

## Wire contract (WebCodecs tier)

Per connection: the client sends `{ "action": "start", "tier": "webcodecs" | "mse" }`,
then the server delivers, in order:

1. **`codec-config`** — one JSON text message, before any media:
   `{ "type":"codec-config", "tier":"webcodecs", "codec":"avc1.<PPCCLL>",
   "description":"<base64 avcC>", "coded_width":640, "coded_height":360 }`.
   `description` is the `AVCDecoderConfigurationRecord` for
   `VideoDecoder.configure`.
2. **Access units** — binary frames, **keyframe-first** (no delta is sent before
   the first keyframe). Each frame is a 9-byte header `[flags:u8][pts_us:i64 BE]`
   (`flags` bit 0 = keyframe) followed by the Annex-B payload, so the browser
   builds `EncodedVideoChunk{ type, timestamp }` without a side-channel.
3. **`audio-level`** — JSON text events at ≤10 Hz:
   `{ "type":"audio-level", "seq", "pts_us", "rms_db":[…], "peak_db":[…] }`,
   per-channel dBFS in `(-inf, 0]` (digital silence serialises as `-1e6`).

## Wire contract (MSE fallback tier)

`tier:"mse"` selects fragmented MP4. The first message is
`{ "type":"codec-config", "tier":"mse", "mime":"video/mp4; codecs=\"avc1…\"",
"init_segment":"<base64>" }` (the `ftyp`+`moov` that opens the `SourceBuffer`),
then binary fMP4 media segments, keyframe-first.

## Engine architecture

The preview leg and its server live in `cerastream-core::preview`:

- `leg` — a `GraphSpec` **splice** (`splice_preview`) that taps the raw program
  video through a `tee` into `valve → queue(leaky) → videoscale → 640×360 →
  videoconvert → preview-encode → h264parse(config-interval=-1) → appsink`, and
  taps the program audio through a second `tee` into a `level` element. The
  program path is only re-pointed through the tees, never transcoded — program
  timing is unaffected (separate queues; the preview queue is `leaky=downstream`).
- `leg::PreviewLeg` — live on-demand control: idle holds the preview-encode
  subtree below PLAYING (zero idle cost); a session activates it.
- `framing` / `levels` / `session` — pure (NAL/avcC, dBFS + ≤10 Hz throttle,
  shared-leg session registry).
- `server` — the tokio WebSocket server: config-first + keyframe-first ordering,
  one shared `broadcast` bus for N consumers (one leg), leg activation wired to
  session lifecycle.

The preview encoder is, by default, a lightweight software `x264enc`
(`ultrafast` + `zerolatency`); a platform whose HAL clears a concurrent hardware
encode session can pass its hardware encoder factory instead
(`PreviewEncode::Hardware`).

## Consequences

- CeraUI's preview path becomes "connect a WebSocket to the engine's loopback
  endpoint" rather than "relay UDS records" — less code on the CeraUI side.
- The engine gains a small, loopback-only WebSocket surface. It carries media
  only; all control, auth, and session policy remain on the JSON-RPC control
  socket and in CeraUI.
- The binary UDS preview record format described in ADR-0002 §5 / `schema.md`
  is not used by the WebCodecs/MSE tiers; it is retained only as historical
  context until those sections are reconciled.
