## Pipeline graph builder

Named property writes are checked before entering GObject's setter. Read-only
properties and post-construction writes to construct-only properties return
distinct typed rejections instead of panicking, including live bitrate, switching,
composition and preview controls. This does not add construct-time property
support. See [the property-write contract](notes/property-writes.md).

`cerastream-core::graph` builds pipelines programmatically from
`(PlatformProfile, SourceKind, EncodeSpec, Overrides)` — a typed element list with
properties and explicit links (`GraphSpec`), realized into a live `gst::Pipeline`
element-by-element (**never `gst_parse_launch`** in production). Load-bearing
elements are reached by semantic [`Role`] through typed handles (encoder/overlay/
program-sink/delay), not the ceracoder magic element names. The builder covers every
source the TS `PipelineBuilder` lists; audio codec support is recorded in
[`docs/CRATES.md`](CRATES.md) ("Audio codec support (v1)").

On RK3588, capture normalization performs a NULL→READY trial of the
first-party `rgaconvert` element. A passing trial selects the librga DMA-BUF path;
the pre-island V4L2 compatibility path is retired. If the trial fails, capture
is refused with `no_silicon_converter`; RK3588
never falls back to `videoconvert`. Other platforms retain software I420.

The appsink-terminated readiness probe requests RGA-owned DMA-BUF output in a
cloned graph, without changing live caps negotiation with the MPP importer.
This fixes the encoder-less probe's system-memory allocation refusal. The
[allocation regression note](notes/capture-dmabuf-allocation.md) records
the failing-first hardware test and the separate live switch/tee contract.

A separate query-only board characterization confirms inactive-switch refusal,
the tee's NULL-pool response and the closed preview valve's serialized-query
refusal. A session-owned router now obtains fresh, validated program-encoder
proposals for initial and future switch inputs without depending on preview valve
state. Both codecs pass a short real-HDMI/preview-toggle harness, but the H.265
UI trial stalled and hit the watchdog. The stall is now traced to program-appsink
preroll blocked by the unrecovered idle hardware-preview branch, not repeated
allocation queries. Recovery now accepts the linked hardware shape without its
optional converter, and startup requires completed PLAYING rather than an
unfinished async transition. The next board trial delivered 13.947256 seconds of
H.265 media before an SRT/receiver failure. A subsequent unchanged-candidate run
passed both 60-second receiver gates: H.265 3.663 Mbit/s over 64.118 seconds and
H.264 3.730 Mbit/s over 64.100 seconds. Receiver library selection is now explicit,
but the earlier intermittent cutoff has not been causally attributed or fixed.
SMPTE switching remains hardware-unqualified, but its silent starvation now
reproduces and is fixed locally: synthetic frames are timestamped from the
pipeline clock before rate normalization rather than retaining a lagging
frame-count timeline. Both fallback patterns and shared pixel memory are covered
by portable tests. See the [timing investigation](notes/synthetic-fallback-timing.md).
This is not an end-to-end streaming fix yet. The same note records the regression
tests, evidence limits and restoration of the original board engine/config.

The [generated shape catalog](PIPELINES.md) shows every supported
platform/source/video-codec builder combination. Its one-liners and lossless graph
dumps are byte-locked by `pipelines_doc`. Island capture requires explicit or
probed devices, uses declared MPP decoders, and demuxes SRT explicitly with AAC
audio decode. The preview pool workaround and child encoder preflight remain:
their [retirement gates are deferred](media-island/ledger/phase7.md).

RK3588 also supports an optional two-source composition session. Supplying
`start.composition` builds a primary NV12 DMA-BUF leg and a secondary BGRA
DMA-BUF leg through the same capture resolver, combines them in the first-party
`rgacompositor`, and keeps the existing encode/mux/transport tail. The six
PiP/PbP presets and optional secondary alpha mirror the element's real property
contract. The additional `custom` layout takes an output-frame fraction `rect`;
the primary stays full-frame and the secondary uses even output pixels.
See [custom geometry](notes/composition-geometry.md) for validation and live
write ordering. `change-config.composition` changes layout/alpha/rect directly on the live
element and rebinds a changed secondary through the existing capture recovery
path. Clients offer this only when `get-capabilities.features` contains
`composition`, which requires a real `rgacompositor` READY trial plus two distinct
present video devices with Auto-resolvable capture formats. The inventory includes
devices held by a stream or idle preview, just like `list-devices`; audio and
unsupported-format rows do not count. Presence is not signal readiness. An already
active composition keeps the token during secondary degradation and continues on
the primary through the existing recovery path. Re-read the capability snapshot
after inventory changes; admission and typed capture failures are unchanged.

Explicit `change-config.composition: null` transactionally returns to switching;
an omitted field leaves composition unchanged. Bindings **2026.9.8**, published
2026-09-17, carry the nullable exported contract. The separate engine correction
(#170), first released in engine `v2026.9.5` on 2026-09-17, also
keeps the DMA-BUF proposal reachable when capture cadence before `videorate`
differs from encode cadence. The memory-layout contract remains strict. See the
[lifecycle repair evidence](notes/composition-lifecycle.md).

The secondary source now selects an advertised frame rate **and** resolution no
higher than the configured session mode; a 1080p camera can overlay a 2160p
program without asking its source for 2160p. The compositor output and primary
capture remain pinned to the session. The device-wide fallback for width-list
caps preserves the BRIO's known 4K30 offering; this generalization is host-tested,
not newly board-qualified. See the [source-mode contract](notes/source-mode-ceiling.md).

Losing the composition PRIMARY — pulling the HDMI cable mid-session — is one
fault, not one per leg. `rgacompositor` refuses the frame and GstAggregator then
marks every sink pad failed, so the untouched secondary is forced to post its own
error too; that consequence used to be read as an independent failure of a camera
nobody had touched, while the primary itself was surfaced rather than recorded and
so could never be rebuilt — an onboard HDMI-RX never leaves the device registry,
so nothing else could see it as gone. The fault is now recorded against the
primary, later leg errors in that session are recognised as its consequences and
published nowhere, and the primary's return rebuilds both compositor inputs. A
genuine secondary-only failure against a healthy compositor is unchanged. This is
host-verified only: `snps_hdmirx` offers no software signal-loss trigger, so a
real operator-performed unplug/replug is still the acceptance step. See
[capture-leg resilience §8](notes/capture-leg-resilience.md).

Since 2026-09-23 the absence itself is covered too: after two seconds without
the primary the session switches to the second camera full-frame, and PiP
comes back once the primary has been stable for three seconds. During that
two-second window the compositor genuinely produces zero output (the fault
above is what it is); a genuine compositor fault still stops the composition
the same way. **An in-graph black floor that kept the picture non-zero during
that window was reverted at todo 17** — its board-verification row was OWED
with no board access at all in this execution, and the project's own floor
decision rule requires removing an OWED-or-failed floor rather than shipping
it unverified. Neither the freeze-then-suspend mechanism nor the reverted
floor has been exercised against a real `rgacompositor`; the host stands in
with `fallbackswitch`, and that drill is still owed. See
[capture-leg resilience §11](notes/capture-leg-resilience.md#11-internal-transitions-and-suspensions).

**Same-codec passthrough (Todo 16).** A compressed UVC capture whose codec matches
the requested output can be muxed straight through with **no decoder and no encoder**
(`graph::build_passthrough`: `source → h26xparse(config-interval=-1) → queue → mpegtsmux → appsink`).
The engine picks the capture codec matching the output codec
for the dual-codec `libuvch264src` device (eliminating cross-codec transcode), then a
per-stream `video_passthrough: "auto"|"force"|"off"` policy plus a measured
keyframe-cadence preflight decides passthrough vs transcode. Passthrough removes
encoder bitrate control, so `set-bitrate`/`switch-input` are typed no-ops/errors and
adaptive bonded bitrate keeps re-encoding under `auto`. Losing the passthrough
camera mid-stream no longer ends the session: the engine switches to a black
transcode session and resumes passthrough once the same camera has been stable
for three seconds (host-verified, 2026-09-23). See [same-codec passthrough](agents/same-codec-passthrough-todo-16.md#same-codec-passthrough-todo-16-exists).
