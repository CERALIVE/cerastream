<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## CAPABILITY CONTRACT [PARTIAL]

### Live program output

Check `get-capabilities.features` after `hello` on this connection for
`live-program-output` (`LIVE_PROGRAM_OUTPUT_FEATURE`). Without it, keep
native mode checks. The token describes [change-config](../adr/schema.md#11-change-config--client--server-requestresponse),
not a device mode. Respect platform limits, pipeline overrides and Apply's
[picture check](picture.md).

On a live camera transcode, `resolution` and `framerate` set program
output. Merge either with the other live value, not an idle preset.
Keep the serving camera and its capture family, including after Switch.
Choose a supported size and rate together from that family, then scale
or retime as needed. Another camera offering the output pair is not a
reason to switch. A new explicit pick wins. An unsupported capture
format remains an error.

Keep accepted output through rebuilds and rejoins of this stream only.
Do not save a nonnative pair as an idle camera mode or replay it on a
fresh Start, including after process restart. Never silently transcode
to satisfy a passthrough edit or relax a pending passthrough return.

### Other negotiated features

**Verified microphone routes (schema 0.27.0).**
`MIC_ROUTE_CHECK_FEATURE` (`mic-route-check`) gates `check-mic-routes` and
`start-verified`. Require the token from the running engine on the same socket
as the prepared Start. The package version and exported catalog are not
evidence of support. Use the ordered proofs for the exact prospective local
legs and never retry a failed verified Start as ordinary Start. The engine
rechecks the exact binding when opening the route. The production qualification
list is empty, so the engine does not advertise the token. Publication does not
qualify any receiver or enable a service route. See the
[wire contract](../adr/schema.md#check-mic-routes) and
[program audio contract](audio-switching-phase-1-5.md).

**Idle input meters and mix source follow (schema 0.27.0).** Gate both on
`get-capabilities.features` from the running engine.
`AUDIO_IDLE_INPUT_METERS_FEATURE` (`audio-idle-input-meters`) gates
`set-meter-targets` and per-target `audio-level.input_states`. The engine
advertises it independently of mix readiness. `AUDIO_MIX_SOURCE_FOLLOW_FEATURE`
(`audio-mix-source-follow`) gates targeted `switch-audio` rebinding, the `source`
and `silent-source` Start forms, and `get-audio-mix`. The engine advertises it
with `audio-mix` only when both `audiomixer` and `volume` are available.
`ENGINE_FEATURES` is the full catalog, not evidence of runtime support: gate on
the engine's own `features` array, not on the package version, the schema
version alone, or an RPC error. Updating the CeraUI client does not update the
engine. See [the wire contract](../adr/schema.md), schema 0.27.0.

**Lifecycle authority (schema 0.30.0) [EXISTS; host tests only].** Require the
running engine's `LIFECYCLE_AUTHORITY_FEATURE` (`lifecycle-authority`) before
sending `subscribe-events` `authority`, a targeted `stop` or `reload-config`
`live_only`. Lifecycle frames then carry the engine's `stream_id`, `vacant`,
`stop_cause` and `last_end`; a targeted Stop matches its identity before any
effect, and a flagged reload writes nothing for another stream. Without those
parameters every reply and frame is unchanged. See
[the wire contract](../adr/schema.md#lifecycle-authority-0300).
A matched `quarantined` end is final for that stream. Keep Start blocked until
an authority frame proves vacancy, from the same instance after a late verified
release or from its replacement after a service restart, and client-owned
cleanup is complete. Do not retry Stop to clear it. See the
[known Stop and shutdown limits](../notes/session-retirement.md#known-stop-and-shutdown-limits).

**Change receipts (schema 0.30.0) [EXISTS; host tests only].** Require the
running engine's `CHANGE_RECEIPT_FEATURE` (`change-receipt`) before sending
`change-config` `receipt: true`, `get-change-receipt` or `ack-change-receipt`.
Only a `settled` receipt is a verdict; `pending`, `not_found`,
`instance_mismatch` and errors are unknown. Receipts live in the engine process
only, so they do not survive an engine restart. A full table refuses the next
receipt-keeping change instead of dropping one. See
[the wire contract](../adr/schema.md#change-receipts-0300).

**Previous stream history (schema 0.30.0) [EXISTS; host tests only].** The
packaged service can recover its last published Stop evidence in the additive
`hello.previous_stream` field. It never gates current authority or reports
shutdown-only retirement as a Stop. See the same wire contract.

**Current lifecycle snapshot (schema 0.26.0).** Require the running engine's
`STATUS_SNAPSHOT_FEATURE` (`status-snapshot`), then subscribe to `status` with
`snapshot: true`. The one marked status is current lifecycle evidence, not a
new transition. Silence from an older engine is still unknown. See
[the wire contract](../adr/schema.md#0260--current-lifecycle-snapshot).

**Prepare fence (schema 0.34.0) [EXISTS; host tests only].** Negotiate
`prepare-start-fence` alongside `attempt-scoped-start` on the launch socket.
Use `hello.instance_id` and that reply's `prepare_handle`. A null handle
means unavailable. Missing or invalid evidence with the token is not a
reason to retry unkeyed. A fresh handshaked connection needs no capability
probe to send `fence-prepare`. Check the exact pair and `fenced` outcome.
That receipt rules out pending and later reservations for the handle, not
a consumed Start, a live successor or other resources. See the
[wire contract](../adr/schema.md#prepare-fence).

**Attempt-scoped Start (schema 0.25.0).** Check the emitted
`ATTEMPT_SCOPED_START_FEATURE` (`attempt-scoped-start`) before preparing or
sending Start with an ID. That check and Start belong to the same physical
socket. A separately negotiated socket can cancel the exact attempt; it must
never use `stop` as rollback. An attempt ID is wire metadata, not saved
configuration. Streaming evidence is tied to a committed graph, while a
Cancel success requires retained native release and says nothing about a
successor. See [the wire contract](../adr/schema.md#0250--attempt-scoped-start-and-cancel).

**Capture selection clears (schema 0.24.0) [EXISTS; contract tests only].**
The running engine emits `CAPTURE_SELECTION_CLEAR_FEATURE` (`capture-selection-clear`).
Only with that token may a consumer send null `change-config.input_mode` or
`input_id`. Omission retains the live value, concrete values replace it, and null
clears it. START does not change. A cleared mode uses the existing destination
resolver, including output-codec matching; it is not a concrete capture-mode pick.
Capture release planning uses the actual held destination and resolved incoming
kind before teardown, including a default mode. Require the emitted capability,
not the package/catalog/schema alone: older engines collapse null to omission.
The barrier's fresh node reaches the rebuild through discovery's input-ID owner;
runtime, known-good and accepted explicit selections agree before `applied`.
Automatic operator omission remains distinct from the resolved running target.
Confirmed rollback targets retain the same USB identity used by the barrier.
Only an identity match relocates a confirmed target; a reused path alone never
does. A failed candidate restores that target and accepts its actual explicit
selection before reporting `reverted`.
Bindings `2026.11.2` (published 2026-11-16) carried this schema. Updating the
CeraUI workspace client doesn't upgrade a device engine. The implementing
engine release is separate and not yet published. See
[the wire contract](../adr/schema.md#0240--capture-selection-clears).

**Audio mix and free geometry wire types (schema 0.23.0) [PARTIAL].**
The wire accepts optional `audio.inputs` entries (`input_id`, `tracks`,
`gain_db?`, `mute?`, `delay_ms?`), `get-capabilities.audio_mix` bounds, per-input
`audio-level.inputs` (`input_id`, `channels`, `rms_db`, `peak_db`) and optional
`composition.rect` (`x`, `y`, `width`, `height`). `embedded` reserves the selected
network source's audio. Gain is dB, meter arrays are dBFS, per-input delay is
unsigned milliseconds; existing global `audio.delay_ms` remains signed.
Rectangle coordinates and size are fractions of the output frame from 0 to 1,
with `COMPOSITION_RECT_MIN = 0.125`; mix constants declare four inputs and four
tracks, and gain bounds of -60 to +12 dB. Existing six layout nicks stay exact;
`custom` is additional.

Start-time mixing is implemented for up to four inputs and four tracks; see
[program audio](audio-switching-phase-1-5.md). Custom geometry is implemented at
start and live; see [the geometry contract](../notes/composition-geometry.md).
`set-audio-mix` changes gain, mute and delay on a running mix and returns the
applied state; idle and select-one sessions return ParamsInvalid
`audio-mix-inactive`. Per-input levels accompany Track 1's program meter.
A start with empty `audio.inputs` returns ParamsInvalid `audio-mix-empty`.
Mix validation rejects duplicate inputs, invalid or gapped tracks, gain or delay
outside the capability bounds, a simultaneous device selection, disabled audio,
and embedded audio without a network source. Unknown inputs keep the existing
`cerastream.audio.device_not_found` error. Invalid rectangles return ParamsInvalid with
`composition-rect-missing`, `composition-rect-unexpected` or
`composition-rect-range` before applying properties.
Malformed values such as `gain_db: "loud"` return typed
`cerastream.params.invalid` (`-32602`) at dispatch decoding.
`AUDIO_MIX_FEATURE = "audio-mix"` and
`COMPOSITION_GEOMETRY_FEATURE = "composition-geometry"` are declared constants
for negotiation. Both join `ENGINE_FEATURES`; geometry is advertised when
composition is available and a second trial finds both the compositor's `custom`
layout nick and sink-pad `xpos`. Audio mix and its bounds are emitted only when
both `audiomixer` and `volume` factories exist. The capability snapshots remove
this host-dependent key and token before comparison; their bytes stay unchanged.
Bindings `2026.11.1`, published 2026-11-14, carry schema `0.23.0`. Consumers use
these types from CeraUI `packages/cerastream`.
Gate audio inputs and live mix controls on the emitted `audio-mix` token and
`audio_mix` bounds; gate a free rectangle on the emitted `composition-geometry`
token. The exported catalog alone is not evidence that either feature is available.

**Automatic output and route reporting (schema 0.22.0) [EXISTS].**
`encoder.default_codec` is the codec selected when `start.codec` is absent:
`h264` on Generic, `h265` on Jetson, N100 and RK3588. This reports the engine's
existing default; it changes neither `encoder.codecs` nor a saved codec.
Absence means an older producer did not report its default.

`status.active_encode.route_reason` records the session-build decision, retained
across reconnects. Known tokens are exported as `ROUTE_REASONS` in Rust and
TypeScript: `passthrough`, `passthrough-off`, `adaptive-active`, `gop-too-long`,
`gop-unknown`, `not-compressed`, `cross-codec`, `overlay-enabled`, `caps-change`,
`composition`, and `passthrough-suspended`. The last names the transcode session
that replaces a lost passthrough source. Composition and passthrough tokens
are projected from the realized session mode;
ordinary transcode retains the existing passthrough decision's reason. Network
codec announcements carry the same reason as the session's status heartbeats.
Both fields are optional open strings: legacy payloads omit them, and a future
codec or reason must not cause a binding to reject an otherwise valid report.
Bindings `2026.11.0`, published 2026-11-13, carry these fields; consumers read
them through the CeraUI client.
Host tests do not qualify any hardware tuple.

**Live switchability is session truth (schema 0.18.0).**
`engine/session_switch.rs` shares one built/linked/program-switch/state predicate
between `list-switch-targets`, session-derived `active_encode.switch_targets`, and
manual `switch-input` admission. Never infer this roster from `sources[]` or capture
discovery. Passthrough/composition return `[]`; absent roster means legacy/unknown.
Capture rebind completes known-ID `Lost → Probing → Standby` under the commit lock
before clearing degradation or reporting recovery. Automatic selection requires
both an existing pad and an accepted FSM transition before changing the pad or
`Session.active`; a refused transition must never produce a promotion notice.
Bindings version `2026.9.6`, published 2026-09-14, replaces the unpublished `2026.9.6-rc.0` staging marker;
no consumer may link this checkout to obtain wire types.
Synthetic A/ball is explicitly `bt709`; B/SMPTE is explicitly `2:4:7:1`. The latter
reaches the raw encoder boundary locally, but the Rockchip plugin's missing sRGB
transfer case still blocks muxed-VUI U6 (todo 33). No hardware qualification is
implied. Exact shape, regression evidence and limits:
[`docs/notes/session-switch-targets.md`](../notes/session-switch-targets.md).

`cerastream` is the authoritative capability emitter. `get-capabilities` is a distinct
post-hello JSON-RPC method (one new dispatch arm — additive only; `hello` and
`list-devices` are unchanged). The response is split into three tiers:

- **Tier 1 — Platform caps.** SBC-level constraints from `PlatformProfile`
  (`crates/cerastream-hal/src/types.rs`): max aggregate bitrate, supported
  resolutions, supported framerates, board identifier.
- **Tier 2 — Device caps.** Served by `list-devices` (registry-backed, wired to
  `DeviceRegistry`). Not duplicated in `get-capabilities`. A DV-timings receiver's
  `caps[]` carries the signal it is CURRENTLY carrying, not the driver's range
  bounds — see "DV-TIMINGS RECEIVERS".
- **Tier 3 — Encoder caps.** Per-board `bitrate_range` (`RangeInclusive<u32>`),
  supported codecs, and `supported_source_kinds` expressed in the VideoSource-id
  string space (`hdmi`, `libuvch264`, `usb_mjpeg`, `v4l_mjpeg`, `camlink`, `rtmp`,
  `srt`, `test`). `usb_mjpeg` and `v4l_mjpeg` both map to `InputKind::Mjpeg`
  (many-to-one). Generic offers only H.264 through resolved encode slots;
  an H.265 start request retains the typed `codec-unsupported` refusal.

The additive `encoders[]` block is the per-codec engine truth consumed by CeraUI:
`codec`, maximum pixel resolution, maximum whole framerate, normalized raw input
`formats`, and `gates."4k60"`. Item 28 qualifies H.264 High and H.265 Main 8-bit
on Orange Pi 5 Plus at 3840×2160 / 60000/1001 through Sony FX30 → `snps_hdmirx`
NV16 → NV12. Those gates are `measured` only when the existing device-tree probe
finds the exact `xunlong,orangepi-5-plus` compatible on the RK3588 platform.
Rock, unknown identities and other platforms remain `untested`; a platform
override alone is not board evidence. `max_framerate=60` remains a ceiling, not
proof of exact 60/1. The golden and evidence limits live in
[`docs/notes/4k60-qualification.md`](../notes/4k60-qualification.md); see also
[`hardware-validation.md` §3.7](../notes/hardware-validation.md) for the
underlying board drill. Unsupported requested codecs use the ParamsInvalid prefix
`codec-unsupported`; an explicit capture mode absent from the selected device's
media-type ladder uses `input-format-unsupported` and names the format.

### SOURCE-ID VOCABULARY (advertise ⇒ accept) [EXISTS]

**An id this engine ADVERTISES must be an id this engine ACCEPTS.** These are two
different code paths that were free to drift, and did:

| Stage | Table | Spelling |
|-------|-------|----------|
| advertise (`get-capabilities` `sources[].id`) | `cerastream-hal/src/source_kinds.rs` `*_SOURCE_KINDS` | `libuvch264`, `rtmp`, `srt`, `test` |
| accept (`start.pipeline`) | `SourceKind::as_str` (`cerastream-core/src/graph/spec.rs`) | `libuvc_h264`, `rtmp_localhost`, `srt_port_4000`, `test_pattern` |

`Engine::capabilities_impl` (`engine/devices.rs`) copies `VideoSourceDescriptor::id`
onto the wire verbatim, and CeraUI builds its offered-pipeline registry from those
ids and echoes the operator's pick straight back as `start.pipeline` — it never
renames. So the HAL spelling IS the wire contract, and
`source_kind_from_pipeline` matching only `as_str` meant the engine rejected its
own advertised vocabulary with `unknown pipeline id '<id>'` (`-32602`) before ever
opening a device. Live impact: every UVC-H.264/H.265 camera and both network
ingests were unstartable on jetson, n100, and rk3588 (8 board/id pairs; `generic`
was unaffected — it offers only already-matching ids).

Bridged by `HAL_SOURCE_ID_ALIASES` (`engine/hardware.rs`), checked in
`source_kind_from_pipeline` after `TEST_PATTERN_ALIASES` and before the `as_str`
scan. Additive — canonical spellings keep resolving unchanged.

`test` needs no alias row: `TEST_PATTERN_ALIASES` already carried it, which is why
the test pattern was the one HAL id that always worked.

**There is no `libuvch265` wire id.** CeraUI maps BOTH device kinds `uvc_h264` and
`uvc_h265` to the single pipeline id `libuvch264`; the engine then picks the
capture codec matching the requested output inside `libuvc_matched_kind`
(`engine/capture.rs`). `SourceKind::UvcH265` / `libuvc_h265` is reachable only
through the canonical spelling (`dump-pipeline`, golden fixtures), never from
CeraUI.

Drift is now a test failure, not a field report:
`every_advertised_source_id_is_accepted_by_start` (`engine/tests/general.rs`) walks
all four HAL boards and asserts each advertised id resolves — through both
`source_kind_from_pipeline` and the production entry point
`capture_intent_from_pipeline` — to the expected `SourceKind`, reporting every
mismatch at once. Three companion tests pin the table from the other sides (no
stale rows, no redundant alias rows, canonical spellings still resolve).

### DV-TIMINGS RECEIVERS [EXISTS]

A fixed-mode camera answers `VIDIOC_ENUM_FRAMESIZES` / `VIDIOC_ENUM_FRAMEINTERVALS`
with its discrete modes, and GStreamer's v4l2 provider turns those into fixed caps.
An HDMI **receiver** cannot — its mode is whatever the cable carries — so on
`rk_hdmirx` both ioctls fail and the provider falls back to the driver's declared
`[min, max]` bounds. What used to reach the wire was therefore not modes at all:

```
video/x-raw  32768x32768  framerate 0/1  |  2147483647/1
video/x-raw  1920x1080    framerate 0/1  |  2147483647/1
```

CeraUI snaps a cap's resolution DOWN to a rung and its framerate to a rung within
0.01 fps, so `32768x32768` became a `2160p` ceiling while `0/1` and `2147483647/1`
matched no framerate rung at all — the operator saw `Device max: 4K (3840×2160) · —`
with the FPS control `aria-invalid`. **Range bounds are not modes.** Never report
them as such.

`VIDIOC_QUERY_DV_TIMINGS` is the only ioctl that answers what the ranges cannot
(`VIDIOC_G_PARM` also fails on `rk_hdmirx`), and it is fast enough to run per
`list-devices` — ~1 ms, measured on the board. `sources::dv_timings` owns it:

| Probe outcome | Projection |
|---|---|
| `Locked(mode)` | the degenerate entries collapse to ONE entry per media type carrying the real mode; frame rate snapped to the canonical fraction (`60000/1001` for 59.94) when within 0.05 fps, else reported as the exact reduced measurement |
| `NoSignal` (`ENOLINK`/`ENOLCK`/`ERANGE`) | the degenerate entries are DROPPED — a receiver with nothing plugged in has no modes, which feeds Todo 35's signal-less/degraded path instead of a broken empty-framerate control |
| `Unsupported` (`ENODATA`/`ENOTTY`, or the node will not open) | nothing changes; a UVC camera keeps exactly the caps it enumerated |

The probe is gated on `any_degenerate` — a device with honest discrete caps is never
opened. Entries that are already real modes are always preserved, so a device mixing
discrete and range caps keeps everything it can legitimately report.


## Summary from the former README

Schema `0.22.0` adds the engine's automatic output codec
(`encoder.default_codec`) and its session decision (`active_encode.route_reason`).
Published bindings `2026.11.0` carry schema `0.22.0`; consumers need schema `0.22.0`
or later before using these fields. Existing codec offers and passthrough settings are unchanged.
See the [capability contract](capability-contract.md).
