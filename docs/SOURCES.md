## Sources & device discovery

`list-switch-targets` and `active_encode.switch_targets` report already-built
session legs, independently of capture discovery and idle capabilities. Passthrough
and composition explicitly report no program-switch targets. A rebuilt capture
completes its recovery FSM transition before returning to the roster; automatic
promotion never changes the pad or reports a selection the FSM refused.
A capture row reports the negotiated source dimensions and frame rate before
scaling or retiming. If the source mode is unknown, the mode fields are omitted.
Engine **2026.9.3** and bindings **2026.9.6** shipped schema **0.18.0**.
For new fields, merge the Rust wire types, [schema](adr/schema.md) and generated
fixtures first. Then sync those fixtures and update the Zod mirror in CeraUI's
`packages/cerastream` workspace. Do not publish or install an npm client.

Synthetic `a`/`b` legs now carry explicit `bt709`/`2:4:7:1`
colour respectively. The Rockchip encoder's missing sRGB transfer mapping still
blocks the muxed-VUI assertion; this is not a U6 pass. See
[`session switching and colour limits`](notes/session-switch-targets.md).

RK3588 HDMI-RX builds capture caps from **queried source dimensions and rate**,
with pixel format, field mode and color metadata read from the node. The read-only
preflight accepts stale applied dimensions (including the boot-time VGA default);
stock `v4l2src` applies timings during negotiation, and the later PLAYING probe
still requires a real frame. Exact-match progressive
NV12 imports directly; scaled/rate-adapted NV12, NV16 and BGR24 use RGA. NV24 is
`unsupported-format`; interlaced input is `interlaced-unsupported`, never software
deinterlaced. Source changes reuse bounded capture-leg recovery. Capture is
**8-bit SDR only**; mainline has no HDCP support, so protected sources report
generic no-signal. Input/output colorimetry is explicit, with RGB/full-range DVI
defaults. An output range states what the converter will write rather than copying
the source: the composition secondary's BGRA target always declares full range, the
only RGB range librga's CSC can produce. The fork wires caps into its im2d request
and enforces them, so a limited-range RGB claim was refused outright; converted-pixel
correctness remains a separate hardware question.
See [`HDMI-RX negotiation`](notes/hdmirx-negotiation.md).

`cerastream-core::sources` pairs the ingest source builders with hotplug device
discovery. `SourceSpec::build(InputKind)` produces a source leg — v4l2 HDMI/camlink/
MJPEG, UVC-H.264, RTMP/SRT ingest, test pattern, or backend-selected audio — in the same
`graph::spec` types, spliceable into a `GraphSpec`. The engine's
[camera discovery coordinator](agents/video-discovery.md) enumerates
udev video nodes and qualifies modes using stock V4L2. `GstDeviceMonitor`
feeds audio rows into the same `DeviceRegistry`. The registry debounces
churn and emits add, update, remove and `SourceLost` events through the
IPC layer. The kernel driver name distinguishes SoC HDMI-RX from USB capture.

<a id="mjpeg-camera-open"></a>
**MJPEG camera open [EXISTS, host tested].** Each V4L2 readiness probe,
live open, rejoin and idle preview starts with a fresh check before `jpegparse`.
The first picture must have a single valid frame header, scan data and an
end marker. Its dimensions must match the camera input, not the program.
The V4L2 camera supplies one picture per buffer. The check drops a bad
opening buffer in full and judges the next one independently. It removes
itself on the first matching picture. Bytes, padding, timestamps and field
labels pass through unchanged. The sample deadline stays the same.
Other JPEG sources do not use this check.
See `crates/cerastream-core/tests/mjpeg_open.rs`.

Program launch also checks [which camera opened](agents/picture.md) at
READY. A valid JPEG alone cannot establish device identity.

ALSA input strings are classified once as either physical-card addresses or opaque
plugin PCMs. Card addresses continue to use registry identity and `/proc/asound`
hotplug reconciliation. Opaque addresses such as
`bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco` bypass card-presence checks, reach
`alsasrc device=` unchanged, and retain the same meter lease across card hotplug and
program-audio failover/recovery. Engines advertise this support with the
`audio-pcm-spec` feature token.

At the `alsasrc` device write, ordinary ALSA selections retain their exact
spelling, including quoted card labels and wrappers such as `plug:hw:0`.
The engine refuses references to the `file` and `tee` PCMs, including
references in arguments, and rejects backslashes, braces and NUL. Blank
names and the verified microphone manager's private address are not public
selections. Local ALSA configuration is trusted. An accepted name still
needs an installed plugin and a device that supports capture.

The `pcm_lookup` tests use Python 3 and the system ALSA library to expand
stock PCM definitions without opening devices. The compatibility inventory
is `crates/cerastream-core/src/graph/properties/capture_names.txt`.

Audio capture has an explicit backend seam, configured in `/etc/cerastream.toml`
(commented reference: [`packaging/cerastream.toml.example`](../packaging/cerastream.toml.example)):

```toml
[audio]
backend = "pipewire"   # alsa | pipewire
```

Two values, one difference: device **sharing**. `alsa` hands out one capture handle
per card, so the always-on meter sidecar and the program audio leg cannot hold the
same device at once and the engine arbitrates them with the ADR-0007 ownership
lease. `pipewire` lets the daemon multiplex the device, so both open the same target
concurrently and every exclusivity arm of that lease is bypassed —
[`docs/adr/ADR-0010-pipewire-capture.md`](adr/ADR-0010-pipewire-capture.md)
§1.1 classifies each ADR-0007 rule as exclusivity-only or signal-truth. The section
is optional and the default is `pipewire` as of the trixie release, proven end to
end on RK3588 hardware; `alsa` remains fully supported as the rollback hatch — set
it and reboot to return to the single-handle lease path. Validate a candidate file with
`cerastream check-config <path>`; the loader detects both `.toml` and `.toml.example`
filenames as TOML, so the `.example` template can be checked directly without copying
or renaming it.

Shared graph
templates and `SourceSpec` emit `alsasrc device=` for ALSA or `pipewiresrc
target-object=` for PipeWire. The live ALSA program branch additionally uses the
clock-independent drift adapter described in the [ALSA clock notes](notes/alsa-drift.md). A
PipeWire selection without the `pipewiresrc` factory fails graph construction with
the typed `GraphError::AudioBackendUnavailable` and never falls back to ALSA.
`sources/pw_identity.rs` maps the unchanged persisted vocabulary (`hw:CARD=...`,
`plughw:...`, bare card ids, and numeric platform defaults) onto the matching live
PipeWire node's `node.name`, with `object.serial` as the fallback target. Unknown
cards fail typed; another microphone is never substituted.

When a selected PipeWire card exists in `/proc/asound/cards` but has no node,
preflight requests one re-enumeration through the image's executable
`/usr/libexec/ceralive/ceralive-audio-reprobe`. This addresses cards whose profile
set was created without an input signal. It waits on registry notifications and
uses the remainder of the existing three-second budget to probe the returned node.
Missing helpers, refused requests and absent nodes keep exactly the previous outcome:
an operator start returns the same `audio-device-unavailable:` (or device-not-found)
error, and an internal start keeps its lost-source fallback. Existing nodes and
non-kernel selections do not invoke the helper. The image throttles attempts per card for 30 seconds.
Host tests cover this path; physical recovery after a no-signal boot remains unqualified.

The GStreamer PipeWire provider exposes each Node's proplist but not the parent
PipeWire Device object. On an ALSA Node, `alsa.id` is the PCM id rather than the
card id; `alsa.card` / `api.alsa.pcm.card` is the numeric link to that parent card.
The engine resolves that number through `/proc/asound/cards`, whose bracketed token
is the actual `hw:CARD=<id>` value. True ids are matched across all nodes before the
legacy card-name/index compatibility aliases, so a USB card whose name and id differ
cannot be displaced by another card's descriptive name. The dead
`api.alsa.card.id` candidate is not used.

A node need not be ALSA-backed. A Bluetooth microphone publishes a `node.name` and
an `object.serial` and no `api.alsa.*` property, so it has no card alias to match;
the same resolver matches true card ids across the whole node list first, legacy
card name/index aliases second, and a node's own address last. Such a node is then
discovered, listed, selected, opened and metered under that address. The engine gains no Bluetooth vocabulary,
no BlueZ dependency and no MAC parsing for it — a card-less node is simply a node
whose card fields are empty — and the ALSA arm's opaque `bluealsa:` path for the
same hardware is untouched. Program-audio presence re-runs that same live-node
resolution on every actuator decision; it does not reinterpret a bare `node.name`
as an ALSA card. ALSA card and opaque-PCM presence behavior remains unchanged.

Such a node's provider may also advertise a device address, and `list-devices`
carries it verbatim as the additive optional `device_address`. It is read through
the same candidate list as the device path and serial and with exactly as little
interpretation: the engine does not parse the value, does not classify a device by
its presence, and does not branch on it — carrying an address changes no other
field on the record. It is there for the consumer that owns the address space, so
CeraUI can relate a device it already knows to the node the engine lists. Engines advertise this addressing with the
`pipewire-capture` feature token, which is emitted only when the engine is
configured for PipeWire and the image installs `pipewiresrc`.
The live program-audio branch uses that same backend source for initial attach and
three-second preflight through the PipeWire daemon. Unlike ALSA's direct
source→sink probe, the PipeWire probe negotiates through `audioconvert`,
`audioresample`, and the program's fixed S16LE/48 kHz/stereo caps before `fakesink`;
this avoids the real-hardware PAUSED stall of a bare `pipewiresrc → fakesink` graph.
The ALSA check shares one deadline across retries, playback-state changes
and close. A failed close prevents a second open, including a busy retry.
Backend replacement also has a deadline. If the previous device monitor
has not stopped, the engine keeps its handle and refuses to start a second
monitor. A late initialization cannot publish a stale device list.
During [audio backend changes](agents/audio-switching-phase-1-5.md), the
native worker can keep PipeWire discovery running without holding capture.
It checks the daemon cookie before reuse and matches cached nodes to live
serials before reseeding, including when a default microphone was unplugged.

An explicit selection that has no live node still fails within the same bound with
the existing `audio-device-unavailable:` prefix; it never opens another microphone.
Neither does one that is gone while the registry still lists it: the program's streams set
`node.dont-fallback` and `node.dont-move`, so WirePlumber ends a stream whose target is
missing instead of linking it to the default input. The leg then stays on silence and is
rebuilt as described next.
Device-to-silence failover, the three-second rebuild cadence, and sticky recovery
behavior are shared across both backends. A microphone that is only late keeps its
place for one second. One that is gone is replaced by silence at once: a PipeWire
capture reports its own end within milliseconds, and the switch still holds silence
from the last 200 ms, so the sound's timestamps have no hole. An ALSA card reports
nothing to this branch; its removal from the device list ends it at the next check.
The first buffers after a switch are cut to start where the other leg ended. After a registry-confirmed removal, a rebuilt
device leg must deliver a fresh buffer before it can be selected again; the switch pad's
cached `is-healthy` bit alone cannot re-promote a returned-but-not-ready source and stall
the shared mux. PipeWire capture runs in an isolated bridge
(`pipewiresrc → normalize → appsink`); the program graph keeps one stable
`appsrc` device leg for the session. Capture and program share the system monotonic
clock and base time. The bridge [corrects impossibly new timestamps](notes/audio-clock-characterization.md)
and reports capture latency to the program. The 100 ms queue drops audio
more than 20 ms late relative to that latency.
Every PipeWire capture stream, including the meter, joins `pipewire.dummy` through
`stream-properties`; the system driver owns scheduling without device-name rules.
Hotplug rebuilds only that independent bridge,
waits for a real captured buffer, and leaves the program pipeline untouched on sticky
silence until delivery resumes. ALSA keeps its direct single-handle rebuild, with its
stable leg blocked during source replacement.
The always-on meter sidecar uses the same source seam and the same negotiated
conversion/resample/fixed-caps chain on PipeWire; a bare `pipewiresrc → level`
stalls in PAUSED on the shipped system-mode stack just as the old preflight did.
ALSA retains ADR-0007's
acknowledged release/reacquire behind the §14 session barrier. A PipeWire sidecar
stays open concurrently with a PipeWire program and performs no stream-lifecycle
handoff; an ALSA-backend meter target is barred and released there too.
Delivery-confirmed demotion, operator preference, unavailable parking,
and program-tail level attribution remain identical signal-truth rules on both
arms. While the preferred microphone is missing the meter reads unavailable, and its
PipeWire stream never moves to another input (ADR-0007 §11, §14).
On a real PipeWire node removal the parked source proxy cannot be reused:
the add transition rebuilds the sidecar against the fresh registry record, while
later PipeWire metadata refreshes also replace it when the resolved `target-object`
changes. A PipeWire target that opens before it can deliver gets one fresh-proxy retry
after the normal two-second delivery window before it is demoted; ALSA retains its
same-pipeline NULL→PLAYING reopen. The in-stream meter still reads
the shared program tail's `level` element, which SRT ingest audio also runs through. An
RTMP ingest — whose audio chain is built when its audio arrives and so never reaches that
tail — carries its own tap from the same factory, spliced into the embedded-audio chain. That branch is not optional:
an ingest start takes the meter lease and releases the idle sidecar, so a chain
without a tap meters nothing at all for the whole session. Concurrent sidecar
readings prove the idle source but do not overwrite the live program source on the
wire.

The monitor still enables every installed GStreamer provider. On the PipeWire arm,
audio projection accepts only `GstPipeWireDevice` records (the
`pipewire-proplist` namespace), so an installed ALSA provider cannot double-project
the same microphone; PipeWire's real `DeviceAdded`/`DeviceRemoved` bus messages feed
the existing registry path. Committed registry transitions are projected onto the
IPC `device` topic by the engine's registry sink; the registry must never be built
with `NullSink` in production. On the ALSA arm all providers remain accepted and the
stable `hw:CARD=<id>` registry key de-duplicates them. The `/proc/asound` reconciler
is now ALSA-only and remains intact as the rollback hatch.

On the ALSA backend, physical-card discovery treats `/proc/asound` as authoritative for presence. A fresh
ALSA provider probe supplies the preferred description, but if opening a busy PCM makes
the provider omit a kernel-present card, discovery immediately materializes it from the
procfs card long name and capture PCM address. Restart readiness therefore waits only
for the normal registry debounce; it never depends on retry timing to keep a busy USB
microphone in the first post-restart `list-devices` response.

`sources/node_loss.rs` covers the inverse failure: a USB device that is still
enumerated with `uvcvideo` bound but has **lost its `/dev/video*` node**. GStreamer
reports devices by node, so the registry is structurally blind to it; detection
therefore walks `/sys/bus/usb/devices` from the bus side, requires the fault to hold
for a full observation window, and skips libuvc-held devices (whose node absence is
normal). Recovery is a bounded **one-shot** device-level `authorized` 0→1 toggle
behind a stable-identity re-enumeration barrier, and ships **disabled by default**
(`[recovery] usb_reprobe_enabled`) until it is proven against the real state on
hardware. See [node loss and disabled recovery](agents/capture-node-loss-driver-bound-node-gone-task-41.md#capture-node-loss-driver-bound-node-gone--task-41-partial--detection-ships-recovery-ships-disabled).

When `start.pipeline` requests an explicit capture family, that family applies
only to the selected device. Other discovered devices remain fallback legs and
resolve their input kind from their own probed caps; this permits heterogeneous
raw and MJPEG devices in one registry without forcing the raw leg to negotiate
`image/jpeg`.
