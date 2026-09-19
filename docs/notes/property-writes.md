# Checked post-construction property writes

## Contract

PR #186 (`f9596ef3`) exposed a general GObject boundary bug while investigating
`force-live`: GLib's Rust setter panics if `G_PARAM_WRITABLE` is absent **or**
`G_PARAM_CONSTRUCT_ONLY` is present after construction. Checking only property
existence and deserializing its value did not protect that boundary.

`graph::properties` now shares one flag check between `apply_properties` and
`CheckedPropertyExt`. `GraphError::Property` retains its existing factory/property
fields and gains two `PropertyRejection` reasons:

- `ReadOnly`: not writable; no WRITABLE flag.
- `ConstructOnly`: must be supplied during object construction, even though its
  WRITABLE flag is also present.

Ordinary CONSTRUCT is not CONSTRUCT_ONLY and remains writable. The caps special
case retains `GraphError::Caps` for malformed caps but no longer bypasses property
existence or flags. Text deserialization, the Structure/NULL special case, value
types, bitrate units and successful setter behavior remain unchanged.

The typed live setter checks names and write flags. As with the previous typed
setter, its callers must supply the declared value type/range; this is not a
catch-all panic handler and cannot recover a plugin's native crash.

## Coverage and propagation

All production **named** post-construction setters use this boundary:

| Surface | Failure handling |
| --- | --- |
| Graph realization, capture/audio source specs, encoder/overlay handles | Existing `GraphError::Property` or `EngineError::Internal`; preflight fallback and partial-graph teardown remain in place |
| Session construction, source normalization, network ingest, requested pads | Propagate typed build failure; capture-target pad refusal releases the requested pad |
| Direct bitrate / reload / A/V delay | Return engine error; bitrate bounds are committed only after a successful write |
| Adaptive bitrate loop | Log one typed failure and stop that controller, not the engine; no false applied-bitrate publication |
| Video/audio input selection | Reject before active-state commit; automatic-control boundaries log failure instead of panicking |
| Live compositor layout/alpha | Validate both properties before rebind/writes and again before committing configuration; preserve the existing absent-secondary-pad no-op |
| Preview valve/publishers | Return graph errors; engine boundaries report preview failure or decline the optional publisher |
| WebRTC / RTMP | Existing WebRTC `Gst` error or transport `Property` error with object, property and reason |

`apply_properties` already returned `Result`; its callers already propagated or
classified that result. Runtime helpers that previously returned `()` now return
`Result` where a caller can act on it. Direct-control error identities use the
GStreamer object path, so pad failures identify their owning element too.

True object builders and native typed C accessors are not post-construction named
GObject setters and remain unchanged. Test-only fixture setters remain direct.
There is no allowlist of plugins or properties, no RK3588 plugin modification, no
`catch_unwind`, and no implementation of construct-time properties.

## Host regression evidence

`cerastream-core/tests/property_writability.rs` registers a real GstElement
subclass with writable, construct-default, construct-only, read-only and read-only
caps properties. It verifies values, distinct typed reasons, element identity,
preflight probe disposal and graph rejection/rebuild. The runtime typed and string
setters use that same real object. Engine tests additionally drive the actual HAL
bitrate writer against a real read-only uint property and preserve both bitrate
unit conversions.
Two actual engine-control handler tests additionally prove a refused bitrate
update preserves live bounds and a refused switch preserves selection, FSM and
pending metrics. Switch transitions are staged until the property write succeeds.

Failing-first run: three direct application tests reproduced GLib's exact
`property ... is not writable` panic. Mutation control: removing both flag guards
made seven of the ten core tests fail with that panic while all three writable
controls still passed. The guards were restored before final validation.

Final local Rust gate (2026-09-19): `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings`, and the same Clippy command with
`--features webrtc` pass. `cargo nextest run --all` passes **1435 tests** with
11 existing ignored tests; `cargo test --doc --all` passes (zero doctests).
The feature-enabled `webrtc_live` suite additionally passes all ten cases.

No board access, release, package pin change or composition qualification is
implied by this host-only change.
