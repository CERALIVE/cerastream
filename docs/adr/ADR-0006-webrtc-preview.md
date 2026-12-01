# ADR-0006: WebRTC Preview Wire Contract + Release Feature Set

## Status

Accepted — the decision-complete contract for the WebRTC preview tier. It locks
the wire protocol, session model, host-ICE policy, encoder-sharing rule, release
feature set, and image assertions **before** any implementation lands
(implementation is Todo 15; the CeraUI client + 3-browser preflight is Todo 16).

This ADR supersedes the informal signaling sketch in
[`docs/notes/webrtc-remote-preview.md`](../notes/webrtc-remote-preview.md) and the
"default public STUN" wording in [ADR-0002 §5](./ADR-0002-control-ipc.md) /
`README.md`. It amends [ADR-0002](./ADR-0002-control-ipc.md) §5 (preview delivery)
and builds on the [ADR-0002 preview-WS addendum](./ADR-0002-preview-ws-addendum.md)
(cerastream serves the preview WebSocket directly).

## Context

A working scaffold already exists under
`crates/cerastream-core/src/preview/webrtc/` (Task 30). It is **not** starting from
zero — this ADR documents how to WIRE the existing pieces together, it does not
replace them:

- **`signaling.rs`** — a pure, deterministic offerer-side FSM
  (`SignalingMachine`): `New → AwaitingAnswer → Negotiating → Connected` plus
  `Failed`/`Closed` terminals. It models SDP as `SignalingInput::LocalOffer(String)`
  / `RemoteAnswer(String)` and ICE as `LocalCandidate`/`RemoteCandidate`, emitting
  transport-agnostic `SignalingAction`s (`SendOffer`, `ApplyRemoteAnswer`,
  `SendLocalCandidate`, `ApplyRemoteCandidate`, `Emit`). Fully unit-tested.
- **`session.rs`** — `RemoteSessionManager`: the concurrent-session cap
  (`DEFAULT_MAX_REMOTE_SESSIONS = 2`, typed `RejectedLimit`), the per-session ICE
  deadline (`ICE_FAILURE_TIMEOUT_MS = 30_000`), and idempotent `close()`.
- **`ice.rs`** — `StunConfig`, `IceCandidate`, and the **feature-gated live
  consumer** `WebrtcConsumer` (`appsrc → h264parse → rtph264pay → capsfilter →
  webrtcbin`, `ice.rs:116`), with a live attach/detach no-leak test
  (`tests/webrtc_live.rs:34`). cerastream is already coded as the offerer.
- **`tests/webrtc_signaling.rs`** — a pure end-to-end signaling test with a
  simulated `BrowserPeer` (happy path, cap rejection, ICE-timeout-within-budget).

What is **missing** (and what Todo 15 must build against this ADR):

1. The signaling **transport** — the FSM is not yet fed by a real `webrtcbin`'s
   SDP/ICE, nor connected to a browser over any socket.
2. Session **lifecycle wiring** — `RemoteSessionManager` + `WebrtcConsumer` are not
   attached to the preview server's connection lifecycle.
3. The **host-only ICE policy** — `StunConfig::default()` (`ice.rs:8`) currently
   returns **public Google STUN** (`stun://stun.l.google.com:19302`), and the
   config default (`config/mod.rs:223`, `DEF_PREVIEW_STUN_SERVER`) is the same
   Google endpoint. This **directly contradicts** the locked no-STUN LAN policy
   (§5 below); this ADR mandates removing/overriding both defaults.

The transport verdict from prior research (bg_e703b134) is the baseline: **direct
`webrtcbin`, 80–250 ms LAN latency, `gst-plugin-webrtc` 0.15.3 / `gstreamer-rs`
0.25.x compatible.** `webrtcsink` is explicitly **rejected** — it manages its own
encoder and cannot share cerastream's single preview encode leg or its encoder
control (§6).

## Decisions

### 1. Offerer role — cerastream (the engine) offers; the browser answers

**Decision: cerastream is the offerer. The WebRTC media is a single `sendonly`
H.264 video track (engine → browser). The browser is a pure `recvonly` receiver
and produces the answer.**

Justification:

- The existing scaffold, the note, and `README.md` already lock engine-as-offerer,
  and `SignalingMachine` is written offerer-side (`New —LocalOffer→ AwaitingAnswer`).
  Choosing browser-offers would mean discarding a tested FSM — a needless rewrite.
- The engine **owns the media source and the codec parameters** (the shared H.264
  preview leg: profile, level, `payload 96`, `clock-rate 90000`). It is the party
  that can author a precise, correct offer describing exactly what it will send. A
  browser offer would have to speculatively describe a `recvonly` H.264 m-line the
  engine then answers — the browser cannot know the engine's codec params ahead of
  time, so this adds a round of capability guessing for no benefit.
- `webrtcbin`'s standard sendonly-server pattern is `on-negotiation-needed →
  create-offer → set-local-description`, which is exactly what a media producer does.
- Audio is **not** carried in the WebRTC track for v1. Per-channel audio levels
  continue to ride the existing preview-WS `audio-level` JSON frames (ADR-0002
  addendum), unchanged. The WebRTC m-section is video-only, matching the existing
  `WebrtcConsumer` pipeline (which has no audio path).

### 2. Signaling transport — the existing preview WebSocket (`server.rs`); new frame types

**Decision: WebRTC signaling rides the existing preview WebSocket served by
`crates/cerastream-core/src/preview/server.rs` (ADR-0002 addendum) — the SAME
socket that already carries the WebCodecs/MSE `start` handshake and media. The
browser drives the whole handshake over that WS, relayed by the CeraUI backend
proxy (Todo 16). No new socket is opened; no second framing is introduced.**

This resolves a real fork in the scaffold. The JSON-RPC control plane
(`preview-session` method, `messages.rs`: `PreviewSessionParams::Signal { sdp, ice }`
+ `PreviewTransport::Webrtc { sdp }`) was the *original* signaling sketch. Per the
plan (Wave P) and Todo 16 ("over the existing preview WS through the backend
proxy — extend proxy to relay signaling frames"), **the preview WS is the sole
signaling transport.** The `preview-session` JSON-RPC `Signal` action and the
`webrtc` transport descriptor are **retained frozen in the schema** (additive-only,
ADR-0002 §4 — they are not removed) but are **not the active WebRTC path**; they
are marked superseded-by-WS here. The pure `SignalingMachine` is transport-agnostic
and is reused verbatim — only its *inputs* now originate from WS frames instead of
JSON-RPC params.

Two `PreviewTier` enums exist and must be reconciled:

- `cerastream-core::preview::session::PreviewTier` = `{ WebCodecs, Mse }` — used by
  the **WS** (`server.rs::parse_start`). It has **no** `Webrtc` variant, and
  `parse("webrtc")` returns `None` → today a `{"tier":"webrtc"}` WS frame silently
  falls back to WebCodecs. **Todo 15 MUST add a `Webrtc` variant** to this enum (and
  `parse`/`as_str`) so the WS `start` frame can select the WebRTC tier.
- `cerastream-ipc::messages::PreviewTier` = `{ WebCodecs, Mse, Webrtc }` — the
  JSON-RPC enum. It already has `Webrtc`; it stays as-is (frozen).

#### New preview-WS frame types

Convention (unchanged from `server.rs`): client→server text frames carry an
`"action"` key; server→client text frames carry a `"type"` key; media stays binary.
All SDP/ICE payloads are UTF-8 JSON text frames. One WS connection == one WebRTC
session for its whole lifetime; the connection identifies the session, so the
`session_id` is authoritative in server→client frames and ignorable (echo-only) in
client→server frames.

**Client → server (`action`):**

`start` (reuse the existing handshake frame; select the new tier):
```json
{ "action": "start", "tier": "webrtc" }
```

`webrtc-answer` (the browser's SDP answer):
```json
{ "action": "webrtc-answer", "sdp": "v=0\r\no=- 46117... IN IP4 0.0.0.0\r\n..." }
```

`webrtc-ice` (a browser-trickled ICE candidate; both fields required):
```json
{ "action": "webrtc-ice", "candidate": "candidate:1 1 udp 2122260223 192.168.1.20 50000 typ host", "sdpMLineIndex": 0 }
```

`webrtc-ice` end-of-candidates (OPTIONAL, informational — an empty `candidate`;
host-only gathering completes fast on LAN, so the engine treats this as advisory
and does not block on it):
```json
{ "action": "webrtc-ice", "candidate": "", "sdpMLineIndex": 0 }
```

`webrtc-stop` (explicit teardown; a WS close does the same — see §4):
```json
{ "action": "webrtc-stop" }
```

**Server → client (`type`):**

`webrtc-offer` (the engine's SDP offer, emitted right after the session opens):
```json
{ "type": "webrtc-offer", "session_id": "rtc-0", "sdp": "v=0\r\no=- 38217... IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=sendonly\r\n..." }
```

`webrtc-ice` (an engine-trickled ICE candidate — host candidates only, §5):
```json
{ "type": "webrtc-ice", "session_id": "rtc-0", "candidate": "candidate:1 1 udp 2122260223 192.168.1.10 40000 typ host", "sdpMLineIndex": 0 }
```

`webrtc-connected` (ICE connected — media is flowing; mirrors the control-plane
`preview` event `phase:"connected"`):
```json
{ "type": "webrtc-connected", "session_id": "rtc-0" }
```

`webrtc-failed` (a mid-session typed failure; `reason` is the stable
`PreviewFailureReason::as_str()` value — `"ice_failed"` or `"ice_timeout"`):
```json
{ "type": "webrtc-failed", "session_id": "rtc-0", "reason": "ice_timeout" }
```

`preview-error` (a pre-session start failure — REUSES the existing `preview-error`
frame; the cap rejection of §4 adds one new wire reason `"rejected-limit"` to the
`PreviewSourceFailure` reason set):
```json
{ "type": "preview-error", "reason": "rejected-limit" }
```

The engine ALSO emits the existing control-plane `preview` event
(`Event::Preview { seq, session_id, phase }`, `events.rs:166`) on `connected` /
`failed` for backend observability. That is additive and unchanged; the browser
consumes the WS frames above, the backend logs the control-plane event.

### 3. Trickle-ICE candidate flow (both directions)

**Decision: full trickle ICE in both directions, mediated by the FSM.** No
non-trickle / SDP-embedded-candidate mode is offered.

- **Engine → browser.** `webrtcbin`'s `on-ice-candidate` signal fires
  → the host feeds `SignalingInput::LocalCandidate(IceCandidate)` → the FSM returns
  `SignalingAction::SendLocalCandidate` → the server sends a `{"type":"webrtc-ice",
  …}` frame. Candidates are host-only (§5), so on LAN this is a raw RFC 5245 `typ
  host` candidate with the device's LAN IP.
- **Browser → engine.** A `{"action":"webrtc-ice", …}` frame →
  `SignalingInput::RemoteCandidate(IceCandidate)` → `SignalingAction::
  ApplyRemoteCandidate` → `WebrtcConsumer::add_remote_candidate(&cand)` (`ice.rs:240`,
  `webrtcbin.emit("add-ice-candidate", mline_index, candidate)`).
- **Ordering.** The FSM accepts candidates from `AwaitingAnswer` onward (once the
  offer is out) through `Connected`, and rejects candidates before the offer with a
  typed `SignalingError::InvalidTransition` (already implemented + tested,
  `signaling.rs:208-213`). Trickle therefore begins as soon as the offer is sent and
  continues through the answer without a barrier.
- **`IceCandidate` shape.** `{ sdp_m_line_index: u32, candidate: String }` — the
  wire fields map to the browser's `RTCIceCandidateInit`: `sdpMLineIndex`
  ↔ `sdp_m_line_index`, `candidate` ↔ `candidate`. With `bundle-policy=max-bundle`
  and a single video m-line, `sdpMLineIndex` is always `0`.
- **End-of-candidates** is advisory (§2); the engine does not require it and does not
  emit a distinct end-of-candidates frame (host-only gathering is prompt).

### 4. Session ownership + caps (exactly-once teardown)

**Decision:**

- **Max concurrent sessions = 2** (`DEFAULT_MAX_REMOTE_SESSIONS`, config-overridable
  via `[preview] max_remote_sessions`, already plumbed at `engine.rs:512`). The 3rd
  concurrent WebRTC session is rejected with the typed `RejectedLimit { max }`,
  surfaced to the client as `{"type":"preview-error","reason":"rejected-limit"}`
  **before** any `webrtcbin` is created (no resource is allocated for a rejected
  session).
- **Ownership.** A single `RemoteSessionManager` (engine-owned, already at
  `engine.rs:455`, behind a `Mutex`) is the authoritative registry. **Each preview-WS
  connection owns exactly one remote session for its entire lifetime.** The
  connection is the session's sole owner — there is no shared/detachable ownership.
- **Teardown is EXACTLY-ONCE and idempotent.** Every teardown trigger routes through
  the WS driver's detach-then-close path:
  1. drops the session's `WebrtcConsumer` **exactly once** — consuming
     `detach(self)` delegates to `Drop`, which disconnects all owned signal-handler
     IDs, interrupts/drops the retained offer promise and sets the sub-pipeline to
     `Null` once every offer apply it started has settled. It waits at most 1 s; an
     apply still outstanding leaves the graph PLAYING in quarantine, set to `Null`
     when that apply settles, so the driver reaches steps 2-3 without waiting further
     ([why](../notes/webrtc-remote-preview.md#teardown-never-closes-ice-under-an-offer-apply-and-never-waits-unboundedly-2026-12-01)).
     New viewers are refused once 4 graphs are quarantined (`QUARANTINE_LIMIT`).
     Already-admitted viewers can still add their graphs, so at most 3 plus the
     configured viewer slots can accumulate (5 with the default 2 slots).
     The offer callback holds only a weak bin reference and reports the offer only
     after `webrtcbin` applied it; a rejected or dropped apply reports
     `OfferFailure`, and the driver sends `webrtc-failed` instead of an offer. A
     newer offer request interrupts a predecessor whose offer is not created yet, so
     pending requests do not accumulate; an offer already being applied still
     reports.
     Because `detach(self)` takes ownership, it is structurally impossible to detach
     twice; `Drop` covers the not-explicitly-detached consumer path too.
  2. calls `RemoteSessionManager::close(id)` to remove the map entry and release
     the cap slot. The manager does not own the live consumer.
  3. manager close is idempotent (`false` on a second call).
  Host connected/unanswered cycle tests and a stalled-promise negative control
  prove this ownership contract, not universal plugin finalization under faults
  or RSS recovery. See [the lifecycle evidence](../notes/webrtc-remote-preview.md#session-callback-ownership-2026-09-18).
- **The five teardown triggers, all funneling through `close(id)` once:**
  (a) the WS connection closes / drops (browser tab closed, network drop — the
  primary path; the connection's Rust drop guard calls `close`);
  (b) an explicit `{"action":"webrtc-stop"}` frame;
  (c) `IceFailed` from `webrtcbin` (typed `ice_failed`);
  (d) the ICE deadline elapses (`poll_ice_timeouts`, typed `ice_timeout`);
  (e) engine shutdown (all sessions closed).
  A session reached by two triggers at once (e.g. `webrtc-stop` racing the WS drop)
  is closed once — the second `close` returns `false` and is a no-op. This is the
  double-close + drop-mid-negotiation contract Todo 15 tests (§9).

### 5. Host-ICE-only LAN policy (NO STUN) + the mDNS-candidate risk

**Decision: host ICE candidates only. No STUN. No TURN. Ever, in this tier.**

The device and the browser are on the same LAN; host candidates (each side's local
interface addresses) are sufficient and lowest-latency. STUN would add a public
round-trip and a server-reflexive candidate that is useless on-LAN and leaks the
public IP; TURN is explicitly out of scope (there is no relay infrastructure and
none is designed — a hard invariant of this ADR).

**This ADR MANDATES removing/overriding the current Google-STUN defaults** (the
locked contradiction from Context):

1. `crates/cerastream-core/src/preview/webrtc/ice.rs` — `StunConfig::default()`
   (currently `Some(DEFAULT_STUN_SERVER)` = Google STUN, `ice.rs:22-28`) MUST become
   **host-only** (`server: None`, i.e. equal to `StunConfig::disabled()`). The
   `DEFAULT_STUN_SERVER` constant and its assertion in
   `stun_defaults_to_public_server_and_turn_is_absent` are removed/rewritten so the
   default no longer names any STUN server.
2. `crates/cerastream-core/src/config/mod.rs` — `PreviewConfig::default().stun_server`
   (currently `Some(DEF_PREVIEW_STUN_SERVER)` = Google STUN, `config/mod.rs:223`)
   MUST default to `None`. The `DEF_PREVIEW_STUN_SERVER` constant
   (`config/mod.rs:190`) is removed.
3. `webrtcbin` is configured with **no** `stun-server` and **no** `turn-server`
   property set (the `if let Some(uri) = stun.server_uri()` guard at `ice.rs:165`
   then never fires under the host-only default), so libnice gathers host candidates
   only. A pinned STUN URI remains *possible* via explicit config for a future
   non-LAN experiment, but it is never a default and never shipped on.
4. `README.md` (the "default public STUN" line, ~L177) is updated to the host-only
   policy **in the same PR as the code change** (Todo 15, Rule A).

**The mDNS-candidate risk (UNVERIFIED — resolution gate is Todo 16).** For privacy,
Chromium (and, configurably, other browsers) replace a host candidate's raw LAN IP
with an obfuscated mDNS name (`<uuid>.local`) unless the page holds a persistent
media permission. For the browser→engine direction this means the device's libnice
must **resolve `<uuid>.local` via multicast DNS** to reach the browser's host
candidate. If the device has no mDNS resolver reachable by libnice (no Avahi, or
multicast filtered), the browser's host candidate is unusable and ICE fails. This
behavior **differs across Chrome / Firefox / Safari and is UNVERIFIED**. It is NOT
resolved in this ADR by design — the named resolution gate is **Todo 16's 3-browser
preflight matrix** (Chrome, Firefox, Safari × {webrtc connects, mDNS host candidate
resolves, fallback fires}). The risk is *bounded*, not blocking: WebRTC is the
best-effort primary tier and MSE is the guaranteed floor — Todo 16's tier ladder
falls back to MSE on ICE failure, so an unresolved mDNS candidate degrades to a
working MSE preview rather than a broken UI. The engine's OWN candidates are raw LAN
IPs (mDNS obfuscation is a browser feature, not a server one), so the engine→browser
direction is unaffected.

### 6. Encoder sharing — rtph264pay off the existing shared H.264 preview leg; NO second encode

**Decision: the WebRTC consumer is a passive RTP re-packetizer of the ONE existing
preview encode leg (Task 27). There is NO second encoder instance, and `webrtcsink`
is rejected precisely because it would introduce its own encode + encoder control.**

- The WebRTC session subscribes to the same shared bus the WebCodecs tier uses —
  `PreviewServer::publisher()` → `broadcast::Sender<PreviewEvent>`
  (`server.rs:273`). Each `PreviewEvent::Au(au)` (a keyframe-first Annex-B H.264
  access unit) is pushed into the consumer via `WebrtcConsumer::push_au(&au)`
  (`ice.rs:217`).
- The consumer sub-pipeline is `appsrc → h264parse → rtph264pay(config-interval=-1,
  pt=96) → caps(application/x-rtp,…,clock-rate=90000) → webrtcbin` (`ice.rs:116-186`,
  already built). `rtph264pay` only **packetizes already-encoded AUs into RTP** — it
  never re-encodes. `config-interval=-1` sends SPS/PPS in-band with every keyframe,
  and the shared leg is keyframe-first, so a late-joining WebRTC peer gets SPS/PPS +
  IDR promptly.
- The WebRTC session activates the shared leg through the **same** `LegControl`
  activate/deactivate path as any other consumer (the leg idles at zero cost until a
  session connects, and returns to idle when the last consumer — WebCodecs, MSE, or
  WebRTC — leaves). The program encode and the preview encode are untouched; the
  program launch string is unchanged when a WebRTC preview is open (this is Todo 17's
  program-encode-protection assertion).
- **Why `webrtcsink` is rejected (restated as a decision):** `webrtcsink` owns an
  internal encoder and negotiates its own bitrate/codec, which would (a) create a
  second encode of the same video and (b) take encoder control away from cerastream's
  single preview leg and the program encoder's HAL. Both violate the single-encode
  invariant, so `webrtcsink` is not adopted; the direct `webrtcbin` consumer is.

### 7. Release feature-set decision — the `webrtc` cargo feature ships ON in the release deb

**Decision: YES — the `webrtc` feature ships ON in the release `.deb`.** WebRTC is
the *primary* preview tier for Wave P (Todo 16's ladder is WebRTC→MSE); a device
that cannot run `webrtcbin` can never serve the primary tier, so the release build
MUST include it. This requires three concrete changes (Todo 15 implements; the
`.deb`/image edits are the F28 blocking gate):

1. **Bin feature forwarding.** `crates/cerastream/Cargo.toml` gains a `webrtc`
   feature that forwards `cerastream-core/webrtc` (mirroring the existing `rist`
   feature-forwarding pattern). It is off in the crate default (so hermetic
   non-webrtc builds and tests still compile without `gstreamer-webrtc`/`-sdp` dev
   libs), and **enabled at the release build step** in
   `.github/workflows/publish-release.yml` (the `cargo build --release … -p
   cerastream` line becomes `--features webrtc`).
2. **Required GStreamer plugins/elements** for the media path (the plan's set,
   mapped plugin→element):

   | Plugin (Debian pkg) | Elements webrtcbin needs | Role |
   |---------------------|--------------------------|------|
   | `webrtcbin` (gst-plugins-bad, `gstreamer1.0-plugins-bad`) | `webrtcbin` | the WebRTC transceiver/bin |
   | `nice` / libnice (`gstreamer1.0-nice`) | `nicesrc`, `nicesink` | ICE agent (host candidates) |
   | `dtls` (gst-plugins-bad) | `dtlssrtpenc`, `dtlssrtpdec` | DTLS handshake for SRTP keying |
   | `srtp` (gst-plugins-bad) | `srtpenc`, `srtpdec` | SRTP media encryption |
   | `rtp` (gst-plugins-good, `gstreamer1.0-plugins-good`) | `rtph264pay` | H.264 → RTP packetization |

3. **`.deb` `Depends`.** The cerastream `.deb` already depends on
   `gstreamer1.0-plugins-bad` and `-good`; it MUST additionally depend on
   **`gstreamer1.0-nice`** (libnice's GStreamer plugin — a *separate* Debian package,
   not part of `-bad`). `dtls`/`srtp`/`rtp` elements live in the already-depended
   `-bad`/`-good`. The `packaging/README.md` `Depends` section is updated in the same
   PR (Rule A). If the image lacks any element at deploy time, the WebRTC session
   fails typed (`webrtc-failed`) and the client ladder degrades to MSE — but the
   image assertion list (§8) is a **blocking** gate so this degradation is caught in
   CI/board QA, not in the field.

Runtime posture: even shipped ON, the live path is defensive — `WebrtcConsumer::
attach` returns a typed `MissingElement` if `webrtcbin` (or a chained element) is
absent, exactly as the existing factory-missing skip does, so a missing element is a
typed failure, never a crash.

### 8. Image assertion list (`gst-inspect-1.0 <element>` checks)

**Decision: the device image MUST pass `gst-inspect-1.0` for each of these five
elements. This is the ADR-authoritative, finalized list — Todo 15's fail-fast board
loop iterates exactly these:**

```
webrtcbin
nicesrc
dtlssrtpenc
srtpenc
rtph264pay
```

Board verification (Todo 15's BLOCKING gate — a `for` loop, never a `|` pipeline):

```bash
for e in webrtcbin nicesrc dtlssrtpenc srtpenc rtph264pay; do
  gst-inspect-1.0 "$e" >/dev/null || { echo "MISSING: $e"; exit 1; }
done
```

Exit 0 == pass. If any element is missing, the image fix (add
`gstreamer1.0-nice` and/or the missing `-bad`/`-good` element to the cerastream
`.deb` `Depends` and rebuild the image) becomes a **named prerequisite
continuation**: Todo 15 halts and surfaces it rather than proceeding. Rationale for
including `srtpenc` beyond the plan's 4-element example loop: `webrtcbin` will not
complete a DTLS-SRTP media path without the `srtp` plugin, so asserting `srtpenc`
explicitly turns a confusing runtime negotiation failure into a clear, early image
gap. `dtlssrtpenc` (dtls) and `srtpenc` (srtp) together cover both encryption
plugins; `nicesrc` covers libnice; `webrtcbin` and `rtph264pay` cover the bin and
the payloader.

### 9. Failing-test skeleton names for Todo 15 (contract only — names, not bodies)

Todo 15 implements these red→green. The pure FSM/cap/deadline tests **already pass
today**; the NEW tests below MUST fail before the `webrtcbin` + WS-transport
integration lands and pass after (a grep is not acceptable evidence — the plan
requires a real webrtcbin-generated offer/answer flowing through the FSM). Names are
precise enough to implement against with no further design.

**`crates/cerastream-core/tests/webrtc_signaling.rs`** (pure, no GStreamer — extends
the existing simulated-peer suite):
- `host_only_stun_default_sets_no_stun_server` — asserts the post-fix
  `StunConfig::default().server_uri() == None` **and** `PreviewConfig::default()
  .stun_server == None`. RED before the §5 default flip; GREEN after. Also greps that
  no Google-STUN literal survives outside `#[cfg(test)]`.
- `session_teardown_is_exactly_once_and_idempotent` — open a session, `close` it,
  `close` it again; second returns `false`, `active_count()` is `0`, no panic.

**`crates/cerastream-core/tests/webrtc_live.rs`** (feature `webrtc`, real
`webrtcbin`; skips when absent — upgrades the existing attach/detach test):
- `webrtcbin_generates_a_real_offer_sdp_not_none` — attach the consumer, drive
  `on-negotiation-needed → create-offer`, assert the produced offer SDP is non-empty
  and contains an `m=video` line advertising H.264 (`payload 96`). The "SDP produced
  ≠ None" gate.
- `real_offer_answer_flows_through_the_session_fsm_end_to_end` — a localhost
  `webrtcbin` ↔ `webrtcbin` loop: the engine offer → a peer answer → applied through
  `RemoteSessionManager::signal` (the FSM) → `IceConnected`. Proves a REAL
  webrtcbin-generated offer/answer traverses the FSM end-to-end.
- `host_only_negotiation_emits_zero_srflx_candidates` — with the host-only default,
  the localhost loop gathers only `typ host` candidates: assert **zero**
  server-reflexive (`srflx`) candidates are emitted (proves no STUN in effect).
- `drop_mid_negotiation_leaks_nothing` — open a session, produce the offer, then drop
  the session **before** the answer arrives; assert `active_count()` returns to `0`
  and the `webrtcbin` weak-ref no longer upgrades (no leak).
- `double_close_live_webrtc_session_is_idempotent` — close a live WebRTC session
  twice; the second close is a no-op, no double `Null` transition, no panic.

**`crates/cerastream-core/tests/preview_ws.rs`** (WS server integration — extends the
existing preview-WS suite; the webrtc-frame assertions are feature `webrtc`-gated):
- `webrtc_start_frame_opens_session_and_emits_offer_frame` — a WS client sends
  `{"action":"start","tier":"webrtc"}` and receives a `{"type":"webrtc-offer",
  "session_id","sdp"}` text frame. Asserts the §2 WS wire contract (RED before the
  `Webrtc` tier + offer-frame emission land).
- `webrtc_cap_rejection_emits_preview_error_rejected_limit` — opening
  `max_remote_sessions + 1` concurrent WebRTC WS sessions yields
  `{"type":"preview-error","reason":"rejected-limit"}` on the over-cap connection,
  with no `webrtcbin` allocated for it.

## Consequences

- Todo 15 has a decision-complete contract: offerer role, WS frame grammar (with JSON
  examples), trickle-ICE both directions, the exactly-once session/teardown model,
  the mandated host-only STUN flip (with exact file/line sites), the single-encode
  sharing rule, the shipped-on feature set, the five-element image gate, and named
  red-first tests. No further design work is required to implement.
- The `StunConfig::default()` and `PreviewConfig` Google-STUN defaults become
  host-only; `README.md` and `packaging/README.md` are updated in Todo 15's PR
  (Rule A). Any explicit STUN pin remains possible via config but is never default,
  never shipped on.
- The preview WS gains a small WebRTC signaling vocabulary; the JSON-RPC
  `preview-session` `Signal`/`Webrtc` scaffolding is retained frozen (schema
  stability) but superseded as the active transport.
- The mDNS-candidate cross-browser question is explicitly deferred to Todo 16's
  3-browser preflight, with MSE as the guaranteed fallback floor so the deferral
  cannot produce a broken UI.
- `webrtcsink` stays rejected; the single shared preview encode leg remains the only
  encode, protecting the program encoder and Todo 17's latency/program-protection
  gates.
