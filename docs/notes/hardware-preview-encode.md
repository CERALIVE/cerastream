# Hardware preview encode

**Status:** shipped as the RK3588 default for both live and idle preview. The idle
pipeline releases its encoder synchronously before stream graph construction.

The preview branch encodes a small copy of the tapped program video, sized as
[Local preview](../PREVIEW.md) describes. That
encode has always been software `x264enc`: cheap, portable, and correct on every
board. A board with a spare hardware encode session can now be told to use it
instead, through one config knob.

Nothing about this changes the program encode path, its bitrate control, or the
WebRTC tier's no-re-encode contract.

**Live-leg recovery (2026-09-06).** Hardware preview has no separate
`preview_convert`. `PreviewLeg::from_pipeline` recovers both linked shapes:
caps→encoder, or caps→converter→encoder. All other gated elements and their
links remain required; the converter, when present, remains part of the NULL
idle gate. This allows session installation to deactivate the hardware subtree
before the parent starts, instead of leaving an asynchronous preview sink
waiting behind a closed valve and blocking program preroll. Startup separately
requires completed PLAYING with no pending transition within its five-second
state wait. Tests and the board results (both subsequent sustained codec trials
pass; the earlier intermittent receiver cutoff remains unattributed) are in
[`capture-dmabuf-allocation.md`](capture-dmabuf-allocation.md).

---

## 1. The knob

```toml
[preview]
preview_encode = "hardware"   # default; "software" where the live profile permits it
```

- **Persistent fact:** `PreviewConfig::preview_encode`
  (`crates/cerastream-core/src/config/preview.rs`). Absent from an old config ⇒
  `hardware`, via serde default. An unknown token is a typed parse error, never a
  silent default.
- **Mutation:** the additive `preview_encode` field on **`reload-config`**
  (`crates/cerastream-ipc/src/messages/reload_config.rs`). Absent ⇒ unchanged.

On RK3588 this is a preference, not permission to use a software pixel path. For
a bound live preview, the engine uses the HAL's RGA/MPP branch if its encoder
passes preflight, including when the saved request is `software`. Otherwise the
optional branch is omitted. Already-connected clients, including WebRTC, and
clients that connect or reconnect during the omitted session receive the existing
`preview-error` with `reason: "pipeline-failed"`. The program still goes through
the full silicon-only audit. A viewer that then sends `webrtc-stop` closes the
socket; a viewer that stops answering pings is disconnected. Preview demand is
released as soon as the failure is reported.
The `rk3588-live-preview` journal warning records the request,
decision and reason. The preference isn't rewritten. Encoder selection for idle
preview and for other profiles is unchanged. Separately, on every profile, an
idle-preview bus error after PLAYING ends WebRTC media and sends a
[typed preview error](webrtc-remote-preview.md#a-preview-source-failure-ends-webrtc-media).

### Why `reload-config` and not `change-config`

The preview encoder element is fixed when the session graph is built
(`engine/build.rs` → `splice_preview`); activation later only raises the branch
out of NULL and opens its valve (`preview/leg.rs`). There is therefore no such
thing as swapping it mid-session.

`change-config` transactionally REPLACES a live stream — using it here would mean
restarting a live stream to change a preview setting. `reload-config` is the
idle-safe partial-update surface, so the setting is written to the authoritative
config and **takes effect on the next stream session**. Operator-facing helper
text must say exactly that.

The handler WRITES the config; it does not echo the request
(`engine/reload.rs`). The acceptance test proves the difference: it sets the
mode, then asks what the next session build resolves — an echo-only handler fails
it.

---

## 2. Where the encoder comes from

The platform publishes an OPTIONAL `PreviewEncoderSpec`
(`cerastream-hal/src/preview_capability.rs`), reached through the single lookup
`cerastream_hal::preview_encoder_for(kind)`. RK3588 is the only board that
publishes one today.

The descriptor is COMPLETE on purpose — a factory name alone leaves a consumer
guessing how the bitrate is spelled, what unit it is in, how keyframes are named,
and who repeats SPS/PPS. `engine/preview_encode.rs` flattens it into the
`(property, value)` writes the element actually needs:

- every `static_properties` pair (this is where the rate-control mode is pinned),
- the keyframe interval, in the unit the descriptor declares,
- the bitrate, scaled from `PREVIEW_BITRATE_BPS` by the descriptor's own divisor.

**This flattening is load-bearing.** The `PreviewEncode::Hardware` variant used to
carry only a factory name and realized a BARE element, which meant the encoder
silently inherited whatever rate control its plugin package defaults to — and
that package is versioned independently of this engine.

`cerastream-core` never sees any of it as platform data: it receives an opaque
list of property writes. It cannot do otherwise — `cerastream-core` does not
depend on `cerastream-hal` at all, and
`cerastream-hal/tests/preview_selection_layout.rs` fails the build if a generic
preview/config/IPC module names a board or a hardware factory.

---

## 3. The outcome taxonomy

Four outcomes, deliberately distinguished. A refused hardware encoder is never
replaced by software: the preview is unavailable instead, and the journal says
why.

| # | Situation | Result | Reported |
|---|-----------|--------|----------|
| a | platform publishes no preview capability | software | **nothing** — nothing was refused |
| b | capability published, factory not installed | no preview | `pipeline-failed` preview error; journal names `FactoryMissing` |
| c | factory installed, refuses a declared property | no preview | `pipeline-failed` preview error; journal names the property |
| d | built fine, then failed a state transition | existing preview error path | unchanged |

The resolver returns no encoder for (b) and (c), so no caller can splice
software in its place. Live and idle preview both leave the branch out, report
`pipeline-failed` to the preview client, and leave
`status.preview_encoder_realized` absent. The stream itself is unaffected.

(a) is not a refusal: the toggle is never offered on a board that publishes
nothing, so there was no hardware request to refuse. (d) is deliberately not
handled here — once the graph is built the encoder is not swapped mid-session; a
state-transition failure surfaces through the preview leg's own error path,
exactly as a software preview failure always has.

The engine logs the outcome once at session build, so a board that quietly lost
hardware preview is diagnosable from the engine log alone.

---

## 4. The (c) preflight — a real check, at a real seam

`RealizedGraph::realize` used to apply every non-caps property with
`set_property_from_str`. That call **panics** on an unknown property name and on
a value that fails to deserialize. Fine for specs the engine authors itself;
unacceptable for a spec supplied by a platform descriptor, because "this element
takes this property" is a claim about the running image, not a compile-time fact.

`crates/cerastream-core/src/graph/properties.rs` replaces it:

- `apply_properties` looks each property up on the REAL element class
  (`find_property`) and deserializes the value against that property's own
  `ParamSpec` before writing. A failure is the typed
  `GraphError::Property { factory, property, rejection }`.
- `realize` applies properties BEFORE `pipeline.add()`, so a rejected element is
  never reachable from the pipeline, and tears down every element it already
  added before returning.
- `preflight_element` runs the same check on a throwaway probe so the engine can
  decide before splicing. The probe is set to NULL and dropped before the call
  returns — proven, not asserted: `preflight_element_probe_for_test` hands back a
  `WeakRef` the teardown test upgrades.

The failure fixtures drive this seam for real. `x264enc` genuinely has no
`rc-mode`, and `speed-preset=not-a-real-preset` genuinely does not parse — the
same code path a board with a mismatched plugin package takes. No mocks.

---

## 5. What is NOT touched

- **Program encode and its bitrate control.** Untouched.
- **The WebRTC tier.** It consumes the preview branch's already-encoded access
  units (`appsrc → h264parse → rtph264pay → webrtcbin`) and must never encode.
  Pinned by `crates/cerastream-core/tests/webrtc_no_reencode.rs`, which is
  deliberately NOT feature-gated — `webrtc` is off by default, so a gated
  assertion would silently not run.
- **The Annex-B tail.** `h264parse config-interval=-1` plus the byte-stream
  capsfilter are identical on both encoders; a late-joining WebCodecs/MSE
  consumer sees the same wire format either way.

---

## 6. Idle preview lease

Cleanup acknowledgement now includes releasing the worker's pipeline clone and
joining the completed worker. A timeout retains the same cleanup request for a
retry, not another NULL thread. The existing fail-closed handoff remains; no
bounded in-process operation can cancel a permanently wedged native driver call.
See [C3 ownership evidence and limits](idle-preview-cleanup.md).

On RK3588 the idle pipeline uses the same HAL descriptor and `mpph264enc` property
set as the live branch. `SharedPreviewLeg::enter_session` claims session mode first,
then drives the idle pipeline to NULL and waits for the bounded acknowledgement
before `build_session` may open the program graph. A missed acknowledgement fails
the start as `preview-encoder-busy`; it never races two encoder owners. Stop and
failed-start paths call `leave_session`, which reacquires idle preview only after
the stream pipeline has released its resources. This is the acknowledged handoff
shape established by ADR-0007, applied to the video encoder lease.

---

## 7. Hardware validation

**Not yet run on a board.** Every branch above is proven on a dev host with
synthetic descriptors against real GStreamer factories, which covers the
selection logic, the property contract, and the fallback taxonomy. It does NOT
cover: whether RK3588's `mpph264enc` sustains a concurrent second session
alongside the program encode, what that costs, and what it does to preview
latency. Treat `preview_encode = "hardware"` as unvalidated on hardware until
that drill runs — see [`hardware-validation.md`](hardware-validation.md).
