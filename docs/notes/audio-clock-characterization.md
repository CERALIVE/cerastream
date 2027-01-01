# Audio clock and hand-over characterization

This opt-in integration target checks capture clock policy and the bounded audio
hand-over [EXISTS]. It does not qualify physical HDMI, USB or Bluetooth capture,
board clock drift, or long running A/V synchronization. The original
characterization measurements are retained below.

Run from the repository root:

```sh
CERASTREAM_RUN_REAL_PIPEWIRE=required cargo test -p cerastream --test real_pipewire -- --nocapture
```

Without the environment variable, daemon cases print `SKIP` and return before
opening GStreamer or starting a process. In required mode, missing tools are a
failure. Prerequisites are PipeWire, WirePlumber 0.5, `pw-dump`, `pw-top`,
`pw-cli`, `pw-metadata`, `inotifywait`, GNU `timeout`, and GStreamer's `pipewiresrc`, `appsink`,
`appsrc`, audio conversion and test-source plugins. The stock configuration
files must exist under `/usr/share/pipewire` and `/usr/share/wireplumber`.

Each daemon case runs in a fresh child process so GStreamer's cached PipeWire connection
cannot cross cases. Its private temporary directory owns `PIPEWIRE_RUNTIME_DIR`,
`XDG_RUNTIME_DIR`, configuration, state and cache. Stock configurations are copied
there; a `pipewire.conf.d` fragment adds exactly one virtual capture source.
The fixture removes inherited PipeWire configuration overrides and disables
WirePlumber's hardware monitors and D-Bus. Capture uses virtual sources on
the private PipeWire daemon, not a physical microphone or the user's server.
Discovery can still enumerate host ALSA devices: GStreamer enables all audio
source providers, and the ALSA backend reconciles cards against `/proc/asound`.

The discovery cases also replace the daemon on the same private socket,
check empty and unavailable providers, and unplug a second virtual source
after changing the default. Where the host plugin leaves the device object
unchanged, the fixture makes the target's `device_changed` substitution
in the native provider list. Removal and reappearance use real nodes.

The socket watcher subscribes before the daemon starts. `pw-dump -m` supplies
node-appeared and running-state events; GStreamer state transitions and sample
delivery also have bounded waits. There are no sleep-based synchronization
windows. Every private test has a 100-second process-group timeout, including its
daemons. Normal teardown sets GStreamer pipelines to NULL, kills and reaps each
daemon and observer, joins reader threads and removes the directory. Receipts
and exit statuses appear in `--nocapture` output.

The driver observations parse the parent/child grouping in `pw-top -b -n 2`,
using registry IDs to distinguish the stream, virtual source and Dummy-Driver:
both `+` and `=` mark followers (`=` denotes asynchronous nodes).

- C1: the virtual source has `node.driver = true`, `priority.driver = 2000`,
  and no group override. Both source and capture stream follow that source.
- C2: the actual shared engine source constructor gives `pipewiresrc`
  `node.group=(string)pipewire.dummy` in its `stream-properties`. The printed
  PASS/FAIL means whether **both** source and stream follow Dummy-Driver.
  A separate case realizes the actual meter-sidecar graph and requires the same
  driver relationship.
  Native program sample age is measured in the output appsink's delivery callback.
  The sink holds at most two buffers and a non-blocking one-slot channel retains
  the first delivery-age observation while `pw-top` runs; no queued PCM is aged
  later when the test reads it.
- C4: only the virtual source gets `node.group = pipewire.dummy` and
  `priority.driver = 0`; there is no stream property. PASS/FAIL has the same
  meaning as C2.

The missing-microphone case opens the same constructor and bridge on a source that is not
there, while the session's own source is the default input. The capture must fail. Once the
microphone is plugged in, the stream must hear that one alone, and fail when it is pulled.
PipeWire 1.6.12's `pipewiresrc` takes up to 30 seconds to close a refused stream, so the case
is slow there; 1.4.2 closes at once.

C3 starts a live `audiotestsrc` through the engine's actual capture-bridge builder.
Capture buffers carry a source-time PCM marker after conversion, immediately
before the capture sink. Five seconds of capture-buffer events elapse before
starting the program side through the engine's actual receiver builder.
The first non-silent delivered marker gives sample age against the same
monotonic clock. This deliberately does not use the rewritten program PTS as
the capture timestamp. Generated silence is excluded from sample-age measurement.
The historical `c3_delayed_program_receives_one_second_old_audio` test name is
retained as the regression identity. Its assertion now requires the first
non-silent sample to be at most 100 ms old, then every non-silent sample to be at
most 50 ms old throughout sixty seconds. PCM markers wrap modulo 30000 ms so the
longer measurement remains independent of program timestamps.

The missing-device internal-start regression checks the exact native `GstAppSrc`
type, not optional factory metadata. Typed construction can precede loading the
app plugin's factory; unrelated tests can hide that difference in a shared
process. The retained-receiver and active-silence checks must pass in a fresh
nextest process with no PipeWire daemon or runtime directory.

Recorded on November 14, 2026, with PipeWire 1.6.11, WirePlumber 0.5.19 and
GStreamer 1.28.9, against main `bad62e3996f1473f1e46939a3937706e643dea6e`:

| Observation | Result in three consecutive required runs |
| --- | --- |
| C1 | PASS: source and stream are driven by `cerastream-test-source` |
| C2 | PASS: stream grouping makes both follow `Dummy-Driver` |
| C3 | FAIL against the desired 100 ms bound: sample ages 1024, 1031, 1033 ms |
| C4 | PASS: source grouping and priority zero make both follow `Dummy-Driver` |

All five tests (four characterizations plus the driver-output parser regression)
passed in each run. C3's FAIL is the observed latency defect, not a failed
characterization assertion. C2 selects the engine stream-property approach for
the clocking follow-up; these observations do not qualify physical capture.

The original characterization moved shared builders without changing behavior.
The clock fix now groups every PipeWire capture with `pipewire.dummy` through
the shared source constructor. The three-second capture-open wait and capture
ownership remain in `engine/audio.rs`. The test includes the real builder
modules instead of copying their topology or exporting a test-only API.

The 100/20/10 ms interaudio buffer/latency/period candidate still delivered a
1030 ms old first sample in the same harness. Its source applies the smaller
bound only at start, without clearing already retained pre-roll, and rewrites
capture PTS. The selected appsink/appsrc alternative preserves plausible capture PTS on a
shared system monotonic clock and base time, caps the program queue at 100 ms,
and drops samples over 20 ms beyond capture latency at its output. Weak receiver references keep
capture teardown independent. The ALSA source, open budget, silence recovery
and signed pad-offset delay are unchanged.

## PipeWire program timestamps [EXISTS, host only]

PipeWire fix `718675fc4ed1` converts delay to nanoseconds when `pipewiresrc`
has no buffer header. That alone does not guarantee capture timestamps.
For live buffers `gst_pipewire_src_get_times` supplies PTS as the sync time.
`gst_base_src_do_sync` shifts the first stamp to the current running time
and applies that offset to later stamps. This can cancel a constant capture
delay even when the plugin subtracted it correctly.

Check the timestamps that reach the bridge. A native PipeWire packet less
than half a packet old triggers correction for that capture open. From
then on, subtract the delay from the original timestamps even if
a callback runs late. Check again on reopen. Drop packets that would start
before zero. Clamping them to zero cuts into the next packet.
Read packet length from normalized PCM and delay from the live latency query.
Allow at least one packet. The program appsrc reports the delay so the switch
schedules both pads on the same timeline and the mixer can wait for capture.

The query does not say whether an asynchronous cycle is included. On the
image's matched 1.4.2 stack only, assume `pipewire.dummy` means asynchronous
and add one packet to the report. Ungrouped synchronous inputs and 1.6.x
with `4dccddd56439` need no addition. A backport under the same version,
a mixed plugin and library, or a different link policy cannot be identified
reliably this way. C2 checks native delivery and program latency. The four
simulations do not qualify physical inputs.

## PipeWire mix startup

[EXISTS, host only] The program clock runs while devices open. Starting
`audiomixer` at zero lets it send silence for that elapsed time before the
first input arrives. A late first buffer can then reset the output timestamp
without resetting the mixer's frame count. Start at the first input instead.
Set each track's initial position before the per-input delays and queues.
Otherwise a delayed leg arriving first can skip the undelayed leg's sound.
Do not move the program clock or reset the track on a rebind.

A device can also supply empty packets while it starts. For a PipeWire AAC
track with an unmuted device at zero input delay, omit up to 100 ms of
initial all-zero stereo frames before encoding. Keep the first nonzero
frame in either channel at its original sample time. After that frame or
the limit, pass all silence through. A silent track must never wait for
sound indefinitely. The AAC encoder's own padding is separate.

## Switching between a device and silence [EXISTS, host only]

The two legs share a clock but start their packets at different times.
`fallbackswitch` compares packet starts. A packet can start after the last
one started but before it ended. On both ALSA and PipeWire, discard frames
already covered by the previous leg. A 1,024-frame silence packet can cover
a whole 480-frame ALSA packet and part of the next one. In the other
direction, the first silence packet can start late. At a switch only,
prepend zero samples for a gap of at most 1,024 frames. Keep the original
end time, later capture timestamps and longer gaps.

These are two inputs to one program stream. Repeating the same time segment
at a switch makes the AAC encoder drain a partial frame. Keep that segment
across selections and clear the discontinuity on a repaired join. A flush
starts a new timeline.

The switch regression runs the real selector and AAC encoder with simulated
capture stamps, including a replay of the Orange Pi ALSA packet sizes and
timing with drift correction. It checks PCM boundaries, frame counts and
AAC timestamps through two round trips. On hardware, measure the PCM **at the encoder
input**, not just at the capture source. With 48 kHz AAC, each 1,024-frame
packet should advance by 1,920 ticks on the 90 kHz transport clock.

## AAC priming [EXISTS, host only]

At 48 kHz, decoded `voaacenc` output put a PCM impulse 1,600 samples
(33.33 ms) after its input time. This is separate from capture latency.
For each program track, advance the parser's running time at the mux by
that amount unless the encoder reports lookahead or marks leading padding
on the first packet. This does not change the input meter, user delay,
video clock or Opus. Switching inputs does not apply the correction again.

The mux omits packets starting before running time zero rather than giving
several packets the same timestamp. When PCM starts at zero the first two
AAC packets fall before zero. The first remaining packet starts about
9.33 ms into the program. This can cut the first 448 input samples.

For the continuous-noise switch check, count leading quiet separately.
Allow up to 1,600 quiet frames at 48 kHz only if the span starts at sample
zero. Check both the encoder input and decoded recording. Require the two
commanded mutes and no other quiet spans of 1 ms or longer. This allowance
does not excuse missing samples, overlapping buffers or a timestamp gap.

The host tests inject stereo impulses before and after a switch to silence
and back, through the ALSA and PipeWire program branches. They check decoded
times in a transport stream recording and require the loopback SRT listener
to receive identical bytes. These are not physical capture measurements.

## Summary from the former README

The opt-in [real PipeWire audio characterization](audio-clock-characterization.md)
records capture drivers and delayed program sample age in a private daemon pair.
It runs with `CERASTREAM_RUN_REAL_PIPEWIRE=required cargo test -p cerastream --test real_pipewire -- --nocapture`.
The [ALSA drift characterization](alsa-drift.md) compares source-time
PCM with an independent clock for four simulated hours at each required skew.
Physical capture and listening qualification remain separate.
Raw Cargo unit tests also serialize independent synthetic live-mix fixture
lifetimes; the [audio test contract](../agents/audio-switching-phase-1-5.md)
describes their resource admission and unchanged assertions.
