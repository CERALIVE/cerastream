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
the already-encoded preview AUs into RTP. On session end the consumer disconnects its
signal handlers, interrupts its retained offer promise, and sets the sub-pipeline to
`NULL` through one `Drop` path. See the measured ownership boundary below; object
release is not a claim about RSS or CPU returning to baseline.

### Session callback ownership (2026-09-18)

`WebrtcConsumer` owns the IDs returned by all three signal bridges: negotiation,
local ICE, and ICE-state notification. `detach(self)` consumes the owner and runs
the same cleanup as implicit drop, disconnecting those handlers before pipeline
shutdown. It retains at most one offer promise, interrupts a superseded request,
and interrupts/drops the current promise on teardown. Interruption happens outside
the mutex because GStreamer invokes the change callback synchronously. The promise
callback uses a weak bin reference, breaking the queued-task/promise/bin cycle.
Already-dispatched callbacks may finish; interruption is not a thread join.

Host evidence on GStreamer 1.28.7 distinguishes two claims:

| Scenario | Before | After |
|---|---|---|
| 20 connected + 20 never-answered API cycles, with a temporary external bin observer | all three callback captures survive detach in every cycle | zero callback captures after every detach/drop |
| Same cycles after releasing the observer | bin finalizes already | bin finalizes |
| Real `create-offer` action intercepted to hold its actual pending promise | bin and callback survive detach | bin and callback released; promise interrupted |
| Real preview WS, 20 connected + 20 never-answered cycles | not an unconditional-host-leak claim | exactly one server bin observed per cycle, zero retained after teardown |

The connected WS arm exchanges SDP and host ICE with another `webrtcbin` and
receives at least 60 RTP packets from real x264-encoded AUs before sending
`webrtc-stop`. The unanswered arm keeps publishing media after the offer, never
sends an answer, and closes the socket. A test-only GStreamer tracer holds weak
references to the production server's bins; no production observation hook exists.
These are bounded host tests, not the complete 30-second timeout/mDNS scenario.

Regression commands:

```sh
cargo test -p cerastream-core --features webrtc --test webrtc_live -- --nocapture
cargo test -p cerastream-core --features webrtc --test webrtc_ws_lifecycle -- --nocapture
```

Removing handler disconnection restores `[1,1,1]` retained captures on both
20-cycle arms. Removing promise interruption retains one callback even with the
weak bin fix. Deliberately forgetting the production WS consumer makes the tracer
fail on its first cycle. None of those mutations ships. The WS test requires its
media plugins rather than silently skipping; CI explicitly selects its binary.

**Separate follow-up:** `appsrc` still uses `block=false`, no `leaky-type`, and
advisory `max-bytes`. A never-answered session can queue media until detach or the
existing ICE deadline. Queue limits, C1/C3 sidecars/rebuilds, and board-only capture
paths are unchanged. No RSS acceptance row is closed: ordinary host cycles already
freed the bin, and the demonstrated promise-retention case is fault-injected.
The device's GStreamer 1.26.2 stack remains a separate qualification boundary.

### Teardown never closes ICE under an offer apply, and never waits unboundedly (2026-12-01)

Ubuntu 26.04 CI runners (GStreamer 1.28.2, libnice 0.1.23) aborted three different
WebRTC tests with `double free or corruption (out)`; no failed Ubuntu 24.04 run
shows it. webrtcbin 1.28 closes its ICE agent in `READY_TO_NULL` before joining the
thread that applies descriptions. Closing removes the libnice streams, so a host
candidate that thread emits afterwards is looked up for a missing stream, and
GStreamer 1.28.0-1.28.7 (`gst_webrtc_nice_fill_local_candidate_credentials`) stores
its uninitialized credential locals in the candidate and frees them. libnice does
not decide the outcome: 0.1.21-0.1.23 report success without writing the
credentials, and 0.1.24 reports failure, which 1.28.0-1.28.7 only `g_warn_if_fail`
before using the same uninitialized locals. Only GStreamer 1.28.8 or later is safe:
it initializes them and returns on a failed lookup (a `Failed to get local
credentials` warning, observed on 1.28.9 with libnice 0.1.24). webrtcbin 1.26, the
device's trixie runtime, joins that thread before closing ICE and cannot crash here.

`WebrtcConsumer` therefore owns every offer apply it starts until the apply settles,
that is until its promise is answered or dropped unanswered:

- `on_offer` receives `Ok(sdp)` only after `set-local-description` succeeded, and
  `OfferFailure` when webrtcbin replies with an `error` structure or drops the
  request. The WebSocket driver turns a failure into `webrtc-failed` (`ice_failed`),
  never an offer frame.
- Teardown refuses new applies and waits at most 1 s for outstanding ones, then sets
  `NULL`. An apply still outstanding is never closed under: the graph stays PLAYING
  with no input (handlers disconnected, nothing feeds `appsrc`), and the apply that
  settles last sets it to `NULL` through `gst_element_call_async`, because it may
  settle on webrtcbin's own thread, which a `NULL` transition joins. Stop, socket
  close and the 30 s ICE deadline therefore return within about a second and release
  the session slot and preview demand.
- An apply that never settles keeps its graph (one idle webrtcbin graph and its
  GStreamer threads, no Rust thread) for the life of the process. New viewers are
  refused once 4 graphs are quarantined (`QUARANTINE_LIMIT`), so they get
  `webrtc-failed` and the CeraUI ladder descends. Already-admitted viewers can
  still add their graphs, so at most 3 plus the configured viewer slots can
  accumulate (5 with the default 2 slots).

Devices (GStreamer 1.26.2) do not need the wait to avoid this crash. It stays
unconditional because it is free on the normal path (the offer reaches the caller
only after its apply settled, so a later teardown finds nothing outstanding) and
because 1.26's own `NULL` transition joins a stalled apply with no bound; the
quarantine bounds Stop there too. No board ran this change.

Parking a real apply after its first host candidate reproduced the CI abort on the
exact 1.28.2/0.1.23 packages under gdb (`nice_candidate_free` from `_on_new_candidate`,
nice.c:690). That interleaving is now
`apply::teardown_never_closes_ice_while_the_apply_emits_host_candidates`: it parks
the apply in a libnice `new-candidate-full` handler and requires teardown to return
first and `streams-removed` (the ICE close) to follow the last candidate. Setting
`NULL` at once closes ICE under the parked apply; an unbounded wait only returns when
the test's 10 s safety release fires. `apply::*` also covers an apply held forever, an
`error` reply and a dropped request; `webrtc_ws_apply` drives the real preview
WebSocket with two session slots through an apply rejection, three quarantines
followed by two admitted viewers with held applies, refusal at both four and
five quarantined graphs, and recovery after those applies settle.

Outside this bound, as before: `NULL` still joins webrtcbin's thread, so a stalled
non-apply task (a remote answer) can still hold teardown; candidates gathered after
the apply (server-reflexive with an explicit STUN server, never shipped) are outside
the ordering.

```sh
cargo nextest run -p cerastream-core --features webrtc \
  -E 'binary(webrtc_ws_apply) | (binary(webrtc_live) & test(/^(apply|ownership)::/))'
```

## The leg's encoder may be hardware — WebRTC still never encodes (Todo 8/9)

"No second preview encode" is a statement about this tier, not about *which* encoder
the shared leg runs. The live encoder preference is:

```toml
[preview]
preview_encode = "hardware"   # default; live RK3588 permits only hardware
```

The WebRTC consumer is unaffected either way. It subscribes to the same already-encoded
access units and only re-packetizes them into RTP, and the Annex-B tail
(`h264parse config-interval=-1` plus the byte-stream capsfilter) is identical on both
encoders — so a WebRTC peer, a WebCodecs client, and an MSE client see the same wire
format regardless of who encoded it. Full design:
[`hardware-preview-encode.md`](hardware-preview-encode.md).

Four scope facts matter to this tier specifically:

* **LIVE branch only.** The idle builder has its own hardware selection and releases
  its encoder lease before building a stream. The saved preference does not control it.
* **The encoder is fixed when the session graph is built.** There is no mid-session
  swap, so the setting rides the idle-safe `reload-config` (never `change-config`,
  which would restart a live stream to change a preview setting) and takes effect on
  the **next stream session**. Writing it changes nothing about a WebRTC session that
  is already attached.
* **Fallback is typed, never silent.** Four outcomes are kept distinct so an operator
  looking at "software" can tell a board that cannot do this from a board whose plugin
  package is wrong:

  | # | Situation | Result | Reported |
  |---|-----------|--------|----------|
  | a | platform publishes no preview capability | software | **nothing** — not a fallback |
  | b | capability published, factory not installed | software | `{"code":"factory-missing"}` |
  | c | factory installed, refuses a declared property | software | `{"code":"property-failure","property":"<name>"}` |
  | d | built fine, then failed a state transition | the preview error path above | unchanged |

  Live RK3588 never splices a software branch. It uses RGA/MPP even for a saved
  Software preference, or leaves preview unavailable if the hardware check fails.

  (d) is the `preview-error` path documented in "A failed leg activation is never
  latched" — it is not special-cased for hardware, because once the graph is built the
  encoder is not swapped.

What the graph actually built is reported on `status` as `preview_encoder_realized`
(`{selected_element?, realized_element, mode, fallback_reason?}`), a sibling of
`active_encode` and absent when no preview branch is spliced. Whether the *board* can
do it at all is the separate, idle-safe `get-capabilities` →
`preview.preview_hw_capability`. **Absence is not `"software"`**, and
`preview_hw_capability: false` is not the same as the field being missing; a consumer
gates its toggle on `preview_hw_capability === true` and on nothing else.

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

## A failed leg activation is never latched

Every preview connection — WebRTC and the WebCodecs/MSE tiers alike — first
(re)activates the shared preview leg for the client's applied `input_id`. When that
activation fails the server answers with the typed `preview-error` frame from
[`preview/leg_control.rs`](../../crates/cerastream-core/src/preview/leg_control.rs)
(`no-source-applied` / `source-unavailable` / `device-busy` / `pipeline-failed` /
`passthrough-active`) so the client can render an honest band instead of an endless
"Connecting…".

Activation is skipped for a connection whose leg is already active and whose
`input_id` is unchanged — that is what makes an instant re-dial reuse the still-warm
pipeline. A **failed** activation must therefore un-latch `leg_active`, or the very
next dial is served silence:

> Client dials `tier=webrtc`, activation fails, the typed reason is sent. No offer
> follows, so the client's 5 s signaling deadline descends the tier ladder and
> re-dials at the next rung — well inside the 2 s teardown debounce, with the SAME
> unresolvable `input_id`. With the failure latched, that second dial takes the
> "already active, nothing changed" path, emits nothing at all, and the operator sits
> on "Connecting…" under the compatibility badge until a media watchdog gives up with
> a misleading "engine accepted the preview but isn't sending video".

`PreviewServer::handle_conn` resets `leg_active` to `false` on
`PreviewActivation::Failed`, so each dial re-attempts and re-reports. Pinned by
`failed_activation_is_reported_again_on_the_next_dial`
(`tests/preview_ws.rs`), which asserts BOTH dials receive
`{"type":"preview-error","reason":"source-unavailable"}` and that the leg saw two
activation attempts.

### A preview source failure ends WebRTC media

The WebRTC driver consumes the same bus, so an established viewer receives a
typed `preview-error` and its media consumer detaches. This applies to the omitted
RK3588 live tap (`pipeline-failed`) and to idle-preview bus errors after PLAYING
on every profile (`device-busy` or `pipeline-failed`).

The failed connection gives up its media subscription and registry entry before
writing the typed error. If it was the last consumer, the normal idle teardown
debounce starts even if the write is stalled. On successful delivery, only
control remains: the socket answers pings, honours `{"action":"webrtc-stop"}`
and Close, and uses the same ping cadence and pong deadline as the other preview
sockets to disconnect silent peers. WebRTC signaling, heartbeat and close writes
each have a five-second limit. If a write fails or times out, the connection
ends rather than reusing a sink that may hold a partial frame.

On a warm re-dial during the same omitted RK3588 live session, the server reads
the leg's stored failure before replaying cached decoder state or negotiating.
Post-PLAYING idle-preview errors are broadcast events only and are not replayed
on a warm re-dial. `webrtc_ws_omitted_preview` covers established and
reconnecting delivery for the omission, unsubscribe, explicit stop, and eviction.
In-memory WebSocket tests stall the writer and check actual registry release and
idle leg deactivation before the write returns, plus heartbeat and Close deadlines.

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
