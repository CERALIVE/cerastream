<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## AUDIO SWITCHING (Phase 1.5)

**Selected card re-enumeration [PARTIAL; host tests only].**
The PipeWire preflight can request the image's executable
`ceralive-audio-reprobe` helper once for a selected ALSA card that the kernel
still lists but the node registry cannot resolve. A registry condition variable
wakes on committed observations, including metadata updates, so waiting releases
the registry mutex. Re-enumeration, node resolution and the final probe share the
existing open budget. Mixed inputs use the same recovery before the mix builder
resolves its nodes; early validation admits only recoverable kernel cards, and the
mix builder admits only inputs whose recovery produced a node. The image throttles
attempts for 30 seconds. A missing helper, a failed helper or no resulting node keeps
exactly the previous outcome: an operator start returns its existing typed error and
an internal start keeps its lost-source (silence) fallback. ALSA capture and ready
PipeWire nodes keep their paths.
See [ADR-0010](../adr/ADR-0010-pipewire-capture.md).

The [isolated real-PipeWire harness](../notes/audio-clock-characterization.md)
checks the shared capture clock policy and bounded, timestamp-preserving audio
hand-over [EXISTS; host virtual source and synthetic PCM only]. Capture streams,
including the meter, join `pipewire.dummy`; physical drift qualification remains
separate.

**Synthetic live-mix fixture admission [EXISTS].**
The engine unit-test fixture admits one test thread's live mix graphs at a time
within a libtest process. Independent synthetic graphs otherwise compete for
real-time mixer deadlines and can insert silence under CPU load. The lifetime
guard is reentrant because a rebuild test retains one graph while constructing
another on the same thread, and it is released only after fixture teardown.
This changes test resource admission, not production clocks or buffering.
All input concurrency, gain/mute checks, spectral thresholds, live-delay bounds,
observation deadlines and pipeline-identity assertions remain unchanged.

The companion bridge-reuse unit regression observes final teardown through a
GObject finalization notification, bounded to three seconds, before its unchanged
zero-live-weak-references assertion. Requesting NULL does not by itself mean every
GStreamer task has released its final object reference.

**Program audio mixing [EXISTS; synthetic live sources only].**
`engine/audio_mix.rs` owns the opt-in `audio.inputs` path. Up to four inputs
feed up to four contiguous tracks, starting at Track 1. Every input has gain
(-60 to +12 dB), mute and a 0 to 2000 ms delay. Device inputs reuse
`ProgramAudioBranch` and its source factory, normalization and device/silence
switch. Each PipeWire input has its own stable appsrc receiver, retained on rebuild.
The actuator checks every device independently; loss of one input leaves the
others running. An `embedded` input starts on silence and receives the selected
network source's audio when its pad arrives.

Each capture opens once per session and feeds a tee; each input takes one branch
of it. After that branch, `volume -> level -> identity -> tee` feeds a queue for
each assigned track. Input delay is a running-time offset on the identity's source
pad. Each queue holds the maximum configured input delay plus one second, with
buffer and byte limits disabled. Each `audiomixer` feeds today's S16LE/48 kHz/
stereo caps and encoded audio tail. Track 1 retains `program_level` and
`a_delay`; later tracks suffix those names with their track number. The global
delay moves every track together. No `audio.inputs` means today's graph, live
source switch and meter stay unchanged. `switch-audio` without `input_id` on a mix
session returns `audio-mix-active`.
`set-audio-mix` changes each named input's gain, mute and
source-pad delay without replacing the pipeline or changing track assignments.
Omitted values stay as applied; the reply includes all three applied values for
each updated input. The whole batch is validated before any write. Unknown inputs
return `cerastream.audio.device_not_found`; idle and select-one sessions return
`audio-mix-inactive`. Applied values are retained in both current session params
and operator intent for rebuilds and reconnects.

**Source follow [EXISTS; synthetic live sources only].** `switch-audio` with
`input_id` re-binds that running leg to another device or to `silence` without
rebuilding the mux or the other legs. `engine/audio_mix/rebind.rs` opens the new
capture off the engine lock, relinks the leg at an IDLE point of its old capture
(never holding the graph lock across that wait) and releases a capture no leg reads,
state-locked so the pipeline cannot restart it on its way out.
The reply waits for the audio the leg already sent to pass each of its encoder
inputs and the pipeline clock, bounded by the delays and queues. If that cannot be
shown within the bound the request is refused with `audio-mix-drain-timeout` and the
leg is put back on its previous capture at once, without an idle point (behind a
stalled encoder none may come). Legs on one device share one capture
(`engine/audio_mix/graph.rs`): on a track both feed, the leg whose `input_id` is the
device (else the first) feeds it, and the others are muted on that mixer pad. The
binding is kept in the saved params for rebuilds and reconnects. The mix actuator
follows live captures by serial, so it never reopens a released one or re-selects a
re-bound leg. A joining capture is gated on its own tee pad until the overlapping
mutes are armed, so no buffer reaches two feeds of one track and the capture's owner
never waits. A program level names the first
leg's card only when that card carried the whole measured interval: the level keeps the
running time it starts at and the graph that measured it, and the leg keeps the time its
binding alone is in the mix. A leg off Track 1, silent or embedded names none, nor does one whose
re-bind was refused, until its next re-bind. The reply and its `switch` event are
assembled under the engine lock after every wait, so neither follows a Stop, and a
re-bind whose client disconnected still sends its event. A level is published under the
meter and engine locks, in that order, and only for the session that still runs.
A refused capture closes once its thread has left the leg, and until then its close
holds nothing Stop takes (an element's state lock, the branch): Stop flushes that thread.

The bus routes `a_in_level_<i>` readings by configured input id and keeps
`program_level` exclusively for Track 1. At the existing meter cadence,
`audio-level.inputs` carries each input's channels, RMS and peak after gain and
mute; silence uses the wire floor sentinel. Mix reporting does not require an
idle capture sidecar. The idle meter coordinator is unchanged. Raising a live
input delay takes effect after already queued audio (at most its previous delay),
then inserts silence equal to the difference on that input; lowering it drops
the difference.
Mixers set `discont-wait` to zero: a source timestamp discontinuity is handled
when it arrives, rather than hidden until a later delay segment resynchronizes
the input. Live pad-offset changes add `new_delay - previous_delay` to the
current offset, so queued audio is not counted as another copy of the old delay.
Synthetic tests cover increases after both 1000 and 2500 ms of flowing output
and an 800 to 300 ms decrease measured with source-time markers in mixed PCM.
On a mix start the first input takes the existing program-meter lease; an
embedded primary takes the program-audio row. The idle meter coordinator stays
unchanged.

The `audio-mix` feature and `audio_mix` bounds are advertised only when
`audiomixer` and `volume` exist. Live synthetic capture tests use Goertzel
measurements at each track's caps filter, decode muxed tracks, inspect stream
counts and A/V origin with ffprobe, and exercise device loss and late embedded
audio. No board, physical capture device, PipeWire hardware throughput or
receiver handling of additional tracks is qualified by these tests. Most
receivers play Track 1.

Live audio source switching is implemented and wired end-to-end (Tasks 17–21):

- **`AudioSwitchGraph`** (`crates/cerastream-core/src/switching/audio_graph.rs`): caps-locked
  two-leg audio `fallbackswitch` graph with a gap meter (`switch_gap_ms()`). Built
  best-effort in `Session.audio_switch`; a build failure disables audio switching without
  affecting the video stream.
- **`switch-audio` IPC method** (additive, not in `V1_METHODS`): drives
  `AudioSwitchGraph::set_active()`; unknown `audio_input_id` → `cerastream.audio.device_not_found`
  (-32006). Schema: `switchAudioParamsSchema` / `switchAudioResultSchema`.
- **`switch.media_class`** on the `switch` event: additive optional field (`"video"` |
  `"audio"`); absent on legacy emitters. `switch-audio` emits `Some(Audio)`;
  `switch-input` emits `None` (behavior unchanged).
- **`reload-config.audio.delay_ms`** (additive): live A/V-sync delay on `Role::AudioDelay`
  (`identity name=a_delay`), applied as a source-pad running-time offset of
  `ms × 1_000_000` ns. Clamped to
  `AUDIO_DELAY_MAX_MS` (2000 ms). No-op on a graph without an `a_delay`
  element. A live raise leaves an audio gap equal to the difference; lowering
  drops the difference. Device, silence and embedded network audio use this
  delay; a late network audio pad and a session rebuild retain the last live
  value. Previously the unsynchronized identity's `ts-offset` moved no audio,
  so an existing nonzero saved delay starts shifting audio with this fix.
  Verified with synthetic live sources only; physical capture and board checks
  remain owed.
- **`get-capabilities.audio_live_switch`** flag: `Some(true)` when the audio switcher is
  present. CeraUI gates live-audio UI on this flag (G2 guardrail — never on version string).
- **A/V-sync harness** (`crates/cerastream-core/tests/avsync_audio_switch.rs`): three tests
  (happy-path pipeline, desync-detection, synthetic unit). Thresholds: `AUDIO_GAP_MAX_MS=40`,
  `AV_PTS_DELTA_MAX_MS=80`, `VIDEO_GAP_MAX_MS=67`. Skips gracefully without ffprobe.
- **Schema version**: `SCHEMA_VERSION = "0.18.0"`, synced in both `constants.rs` and
  `constants.ts` and NEVER moved on one side alone — a Rust-only stamp makes `hello`
  advertise a version whose TS counterpart does not exist. The release pair is engine
  `v2026.9.3` / npm `2026.9.6` (schema `0.18.0`), both published 2026-09-14, replacing npm `2026.9.5`
  (schema `0.17.0`). Verify registry publication before consumption; a prepared
  version is not a published artifact. Full per-version history: [`docs/adr/schema.md`](../adr/schema.md)
  "Schema version history".

Where to look:

| Task | Location |
|------|----------|
| Audio switcher graph | `crates/cerastream-core/src/switching/audio_graph.rs` |
| Program mix builder and actuator | `crates/cerastream/src/engine/audio_mix.rs` |
| Live input writes, `get-audio-mix` and meter aggregation | `crates/cerastream/src/engine/audio_mix/{live,levels}.rs` |
| Mix captures, shared-device tracks and live re-bind | `crates/cerastream/src/engine/audio_mix/{graph,rebind}.rs` |
| Synthetic live mix measurements | `crates/cerastream/src/engine/tests/audio_mix.rs` |
| Audio switch IPC dispatch | `crates/cerastream-ipc/src/dispatch.rs` (`switch-audio` arm) |
| Audio switch engine wiring | `crates/cerastream/src/engine.rs` (`drive_audio_switch`, `Session.audio_switch`) |
| A/V-sync harness | `crates/cerastream-core/tests/avsync_audio_switch.rs` |
| Audio switching tests | `crates/cerastream-core/tests/switching_audio.rs` |
| Audio delay constant | `crates/cerastream-ipc/src/constants.rs` (`AUDIO_DELAY_MAX_MS`) |

