<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## DELIVERABLE MODES (UVC cameras)

A second, independent narrowing runs after DV timings, in the same
`devices.rs::current_modes` seam. It exists because **a UVC camera's advertised
ladder is not a promise either**.

The DJI Osmo Pocket 3 advertises `3840x2160` at 60, 50 and 48 fps and streams none
of them. `gstlibuvch264src` carries a `2ca3:0023` quirk row
(`max_pixel_rate = 248832000`, i.e. 3840×2160×30) whose `negotiate()` refuses all
three. That exclusion used to live ONLY inside the element, so discovery walked the
raw v4l2 ladder and `list-devices` advertised the phantom rates — an operator
selected `2160p50` and got twelve `Unable to negotiate common caps` and no stream
(board `192.168.78.131`, 2026-07-30).

`sources::deliverable` closes the split by asking the capture element itself:

| Verdict | Projection |
|---|---|
| `Accepted(verdict)` | each media type the verdict JUDGED is replaced by the element's filtered ladder for THAT media type, at the position of its first advertised entry; every other media type passes through untouched |
| `Unknown` | nothing changes — the advertised ladder stands |

**A verdict is SCOPED, and that is what keeps the modes honest per media type.**
`DeliverableVerdict` pairs the element's answer with the media types it was ASKED
about, and `refine_deliverable` rewrites only those. A whole-list replacement
cannot express that: it deletes every ladder the element never judged, which on
the Osmo is its ENTIRE 13-mode MJPEG ladder. Three properties follow structurally
rather than by review:

* an H.264 quirk can never subtract (or add) an MJPEG mode — the media types are
  independent ladders on one node, selected by `VIDIOC_S_FMT` pixelformat;
* an answer naming a media type outside its scope is dropped at construction, so
  a buggy element cannot inject phantom MJPEG modes from an H.264-path probe;
* a media type that WAS in scope but the element answered nothing for keeps its
  advertised ladder — the module's "one mode too many beats zero" asymmetry,
  applied per media type instead of once for the whole device.

Board-measured on the shipping Osmo (`2ca3:0023`, 2026-07-31): the v4l2 node
advertises 13 MJPEG modes and 16 H.264 modes, differing by exactly
`3840x2160@60/50/48` — present under H.264, absent under MJPEG. The live engine's
`list-devices` reports 13 and 13: the quirk removed those three H.264 rates and
touched the MJPEG ladder not at all.

`probe_deliverable_modes` instantiates `libuvch264src` and emits its
`filter-deliverable-caps` action signal with the advertised caps plus the device's
USB vid:pid. It **never opens the camera**: the signal is pure caps arithmetic. This
is not optional politeness — opening a UVC device through libuvc detaches
`uvcvideo` and destroys `/dev/videoN` for 0.4–2.0 s, which is its own tracked
defect. The signal is looked up before it is emitted, so a board running an older
plugin degrades to `Unknown` rather than aborting enumeration.

Only `video/x-h264` and `video/x-h265` are in scope — the media types that element
negotiates. MJPEG and raw are reached through `v4l2src` and are never filtered by a
quirk that describes the H.264 path.

Both probes are INJECTED into `map_devices_with` so the whole wire projection is
deterministic with no capture hardware AND no installed GStreamer plugin present.

**SRT latency control (additive).** `get-capabilities` carries an additive optional
`latency_range { min, default, max }` (ms: `100 / 1500 / 5000`, constants in
`crates/cerastream-ipc/src/constants.rs`) — a **continuous** device-side control
(NOT discrete buckets) CeraUI renders as a slider. `start.srt.latency_ms` (and
`reload-config.srt.latency_ms`) drives `SRTO_LATENCY`, set once at connect time in
`crates/cerastream-transport/src/srt.rs::set_latency_flag` — **apply-on-reconnect,
never a live mid-stream mutation** (a reconnect re-enters the connect path with the
new value). When `start.srt.latency_max_ms` (a receiver-advertised ceiling) is set,
`TransportConfig::resolve_latency` clamps the request down to it before the
sockopt and reports the clamp. Both `latency_max_ms` and `latency_range` are
additive-optional; legacy producers/callers omit them.

**SRT FEC encode (additive, capability-gated).** `get-capabilities` carries an
additive optional `fec_capable: bool` (now `Some(true)` — the engine offers FEC
encode). FEC is **device-side and sender-gated**:
`start.srt.fec` carries the sender full-config string (default canonical
`fec,layout:staircase,rows:10,cols:10,arq:onreq`, `DEFAULT_FEC_CONFIG` in
`crates/cerastream-ipc/src/constants.rs`), set on the egress socket's
`SRTO_PACKETFILTER` in `crates/cerastream-transport/src/srt.rs::set_fec_filter`
on (re)connect. **G2 guardrail:** the filter is applied ONLY when
`start.srt.receiver_supports_fec` is `true` — the device is the SRT initiator, so
a packet filter against an unknown/manual receiver risks a hard `SRT_REJ_FILTER`
reject (a filter-config conflict, proved one-sided in srtla Todo 7). When FEC is
applied, `TransportConfig::effective_payload_size` reduces `SRTO_PAYLOADSIZE` (and
the `srt_send` chunk size) to the largest whole-TS payload that leaves room for the
FEC extra header (extraSize 4×32-bit = 16 bytes). `fec`, `receiver_supports_fec`,
and `fec_capable` are all additive-optional; legacy producers/callers omit them.

**SRT receive profiles (additive).** `get-capabilities` carries an additive
optional `supported_profiles: string[]` (the v1 preset catalog — `balanced`,
`low-latency`, `resilient`, `classic`, `low-latency-fec`, from
`SUPPORTED_PROFILES` in `crates/cerastream-ipc/src/constants.rs`) plus a
`profile_catalog_version` semver (`PROFILE_CATALOG_VERSION`, `1.0.0`). A profile is
a named preset CeraUI expands to an SRT/bitrate config; the resolver and the Stream
Tuning card gate which presets they show on these. The active preset the running
stream is under is echoed on the `status` event as `active_profile` (sourced from
`start.pipeline`), emitted on the streaming status at start and on reconnect/drain
resume. `supported_profiles`, `profile_catalog_version`, and `active_profile` are
all additive-optional; legacy producers/callers omit them.

**`InputKind::UvcH265` [PARTIAL]** — added to `crates/cerastream-core/src/sources/spec.rs`.
Reuses the dual-codec `libuvch264src` element (negotiated to `video/x-h265`), parses
with `h265parse`, decodes with the platform decoder, and re-encodes with the board's
existing H.265 encoder. Hardware validation: see
[`docs/notes/hardware-validation.md`](../notes/hardware-validation.md) §3.4.

**Decklink gap (tracked follow-up).** There is no `InputKind::Decklink` variant, no
pipeline builder, and no HAL profile entry for Decklink capture. Decklink is NOT
listed in `get-capabilities` and must not be documented as a supported source. The
n100 parity baseline is adjusted to exclude Decklink. Tracked follow-up: Restore
Decklink capture in cerastream (add `InputKind::Decklink`, builder, and HAL profile
entry). See also [`docs/notes/hardware-validation.md`](../notes/hardware-validation.md).

