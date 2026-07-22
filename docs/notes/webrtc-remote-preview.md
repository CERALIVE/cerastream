# WebRTC remote preview — attach-on-demand (Task 30)

**Decision:** the remote preview tier (ADR-0002 §5) attaches a `webrtcbin` consumer
to **Task 27's existing encode leg** on demand — only when a remote
`preview-session` is requested over the control channel — and releases every
`webrtcbin` resource when the session ends. **Status:** `[EXISTS]`.

---

## What it is

ADR-0002 §5 splits local preview into two tiers:

* **device/LAN tier — WebCodecs over WebSocket** (Task 27): cerastream emits H.264
  access units that CeraUI bridges to the browser.
* **remote tier — WebRTC attach-on-demand** (this note, Task 30): a browser peer
  receives video directly from cerastream's `webrtcbin` over a STUN-assisted
  WebRTC connection, signalled through the existing `preview-session` control
  messages.

Task 30 implements the remote tier as a **consumer of the same encode leg**, not a
new pipeline: there is **no second preview encode**.

## How it attaches (shares Task 27's leg — no second encode)

The Task 27 leg already produces a keyframe-first H.264 access-unit stream
(`crates/cerastream-core/src/preview/leg.rs` → `server.rs` fan-out bus). The WebRTC
consumer (`preview/webrtc/ice.rs`, `WebrtcConsumer`, feature `webrtc`) subscribes to that
**same** stream and feeds a self-contained sender sub-pipeline:

```
(shared Task-27 H.264 AUs) → appsrc → h264parse → rtph264pay → webrtcbin
```

So the program encode and the preview encode are untouched; WebRTC only re-packetizes
the already-encoded preview AUs into RTP. On session end the sub-pipeline goes to
`NULL` and is dropped — every `webrtcbin` element is removed from the graph and freed
(asserted by a weak-reference check in `tests/webrtc_live.rs`), and CPU returns to
baseline.

## Signaling (cerastream is the offerer)

The signaling state machine (`SignalingMachine`) runs the offer/answer + trickle-ICE
protocol over the existing `preview-session` control messages (ADR-0002 §8):

1. `preview-session {action:"start", tier:"webrtc"}` → the engine opens a remote
   session (subject to the cap) and `webrtcbin` produces the **offer**.
2. The offer is delivered to the browser; the browser answers via
   `preview-session {action:"signal", sdp:<answer>}`.
3. ICE candidates trickle both ways via `preview-session {action:"signal", ice:…}`.
4. On ICE-connected the engine emits a `preview` event (`phase:"connected"`); media
   flows.

The FSM rejects out-of-order inputs with a typed `SignalingError` (e.g. an answer
before the offer) and is unit-tested with no GStreamer present.

## Session cap (typed `REJECTED_LIMIT`)

`RemoteSessionManager` enforces a concurrent-session cap (default **2**, from
`[preview] max_remote_sessions`). A request past the cap returns the typed
`RemoteSessionError::RejectedLimit { max }`. The frozen eight-member IPC
`RpcErrorCode` enum (ADR-0002 §4) is not expanded for this; the engine surfaces the
typed limit as a stable, machine-readable internal error
(`preview.rejected_limit: …`) while the authoritative typed value stays in
`cerastream-core`.

## ICE-failure path (typed `PreviewSessionFailed` within 30 s)

Each session arms an ICE deadline (`ICE_FAILURE_TIMEOUT_MS = 30_000`). An
unreachable peer (e.g. STUN disabled + filtered candidates) never reaches
ICE-connected, so the deadline elapses and the session is failed with a typed
`RemoteSessionEvent::Failed { reason: IceTimeout }` — surfaced as a `preview` event
(`phase:"failed"`). The deadline is then disarmed (no duplicate failures) and the
session slot is freed, releasing the `webrtcbin` resources (no leak). The sweep runs
from the `run` supervision loop (`Engine::sweep_preview_timeouts`), no extra thread.

## Host-ICE-only LAN policy (no STUN, no TURN — ADR-0006 §5)

The device and browser share a LAN, so the remote tier gathers **host candidates
only**: `[preview] stun_server` defaults to `None` (no STUN). STUN would add a public
round-trip and a server-reflexive candidate that is useless on-LAN and leaks the
public IP; **TURN is also out of scope** — `StunConfig` has no TURN field and none is
wired. An explicit `stun://host:port` remains possible via config for a future
non-LAN experiment, but it is never a default and never shipped on. The host-only
default is proven by `host_only_stun_default_sets_no_stun_server` (config default is
`None`) and, live, by `host_only_negotiation_emits_zero_srflx_candidates` (the
localhost loop gathers zero `srflx` candidates).

## Environment gating (`webrtcbin`)

`webrtcbin` ships in **gst-plugins-bad** (with `dtls`/`srtp`/libnice for the media
path). It is a **runtime** dependency: the pure signaling/cap/STUN/ICE logic builds
and tests under the default features, while the live `WebrtcConsumer` is behind the
non-default `webrtc` cargo feature. The live test (`tests/webrtc_live.rs`) **skips**
(does not fail) when the element is absent, mirroring the preview-leg
factory-missing skip. The `.deb` recipe (Task 37) must add the gst-plugins-bad webrtc
chain to `Depends` for the remote tier to run on device.

## Evidence & verification

* **Pure contract** (`cargo test -p cerastream-core`): signaling FSM transitions,
  session cap → typed `RejectedLimit`, ICE deadline → typed `PreviewSessionFailed`
  within 30 s with no leaked session (`preview::webrtc` unit tests +
  `tests/webrtc_signaling.rs`).
* **Live consumer** (`cargo test -p cerastream-core --features webrtc --test
  webrtc_live`): `webrtcbin` attach (all elements present) + detach (weak ref no
  longer upgrades ⇒ removed and freed). Runs on a host with gst-plugins-bad; skips
  otherwise.
* **Browser remote peer**: a Playwright Chromium harness drives the browser-side
  consumer (offer/answer/ICE, attach to `<video>`, decoded-frame advance via
  `requestVideoFrameCallback`) and screenshots the advancing remote video. The
  cerastream `webrtcbin` sender half is gated on the element above.

Evidence is written to `CERASTREAM_EVIDENCE_*` env-var paths (the repo never names
the orchestration scratch dir — Rule D).
