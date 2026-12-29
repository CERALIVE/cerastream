# ALSA capture clock drift

## Characterization boundary

ALSA is the alternative program-audio backend. PipeWire remains the default.
The program's clock must remain independent of the capture oscillator, including
when the device disappears. Physical HDMI, USB and board qualification is separate
from the host measurements described here.

The starting engine revision is `5d373a78cfb7c10d95d7df511414ac10f9b00296`.
Its ALSA program leg connects `alsasrc` directly to the shared normalization
chain and uses GstAudioBaseSrc's default skew slaving. Upstream
[`gstaudiobasesrc.c`](https://github.com/GStreamer/gstreamer/blob/1.28.0/subprojects/gst-plugins-base/gst-libs/gst/audio/gstaudiobasesrc.c)
implements `resample` with the same skew algorithm, rather than a resampler.
That algorithm moves the ring-buffer read position when its clock error reaches
the buffer length. It cannot establish continuity by changing timestamps alone.

The image already installs `gstreamer1.0-plugins-bad`. Its
[trixie arm64 file list](https://packages.debian.org/trixie/arm64/gstreamer1.0-plugins-bad/filelist)
includes `libgstsoundtouch.so`, which provides the `pitch` factory. The host has
that factory in GStreamer 1.28.9. A controller steering its floating-point `rate`
property is therefore the first candidate, without an image package addition.
The second candidate, only if the first fails the fixed limits, changes an
integer input rate through `capssetter` before `audioresample`.

## Host method

The baseline fixture derives from the real GstAudioSrc. Its ring buffer and
clock-slaving algorithm are native GStreamer; only the hardware read and
pipeline clock are simulated. The post-capture acceptance driver instead uses
standard GStreamer appsrc, matching the sample-counter timestamps and data
produced after native skew slaving is disabled. It generates the same smooth
source-time quadrature signal and advances a GstTestClock by the elapsed time
for the requested oscillator error. It has no custom producer/consumer read
credit scheduler. Neither sleeps nor workstation scheduling determine the skew.
Separate tests check the native ALSA source properties and exercise the actual
initial/rebuilt program-source construction.

The four cases are +100, -100, +550 and -550 ppm over four simulated hours.
The source uses stereo F32LE at 8 kHz and 100 ms read segments to bound host work.
This is an accelerated functional test, not a wall-clock soak or a load test.
The two channels carry cosine and sine of source time. Their phase witnesses
sample-time jumps independently of presentation timestamps. Every delivered frame
is checked; exact phase re-anchoring at each buffer prevents accumulation of the
small-angle approximation used for ordinary adjacent frames. Large jumps use
exact `atan2`. The sensor test detects both a missing and a repeated 20-frame
region across a phase wrap. Presentation timestamps are compared with decoded
source time and the independent video-clock timeline; offset slope is fitted
by least squares.

The fixed limits are zero discontinuities longer than 2 ms, absolute offset at
most 80 ms, and absolute fitted slope at most 5 ms per hour. The fixture is not
a listening test and does not qualify real ADC latency, hardware timestamp
accuracy, transport, receiver latency, kernel overruns, Bluetooth, or physical
hotplug.

An initial sawtooth marker was rejected as a sensor: its intentional jumps
ring through an interpolating filter. It confused marker edges with drift
corrections. The smooth quadrature signal removes those input discontinuities.
Phase starts in the signed interval around zero, including filter pre-ringing;
mapping a tiny negative initial phase to an entire positive cycle would add an
artificial one-second offset.

## Baseline

With the controller disabled, the test exercises the original GstAudioBaseSrc
skew path against an independent pipeline clock. These November 15, 2026
measurements use GStreamer 1.28.9; every case covers at least 14,400 seconds of
the simulated pipeline clock.

| Capture error | Jumps over 2 ms | Largest jump (ms) | Largest absolute offset (ms) | Fitted slope (ms/hour) |
| --- | ---: | ---: | ---: | ---: |
| +100 ppm | 1 | 100.000000 | 1440.016087 | 359.962914 |
| -100 ppm | 8 | 100.000002 | 200.010060 | -3.510818 |
| +550 ppm | 1 | 100.000000 | 7920.098979 | 1978.910511 |
| -550 ppm | 40 | 100.000002 | 200.055036 | -0.362756 |

The two negative cases illustrate why a small fitted drift slope is insufficient:
large periodic corrections can hold the mean offset while breaking continuity.
The contract test rejects all four cases.

## Candidate evidence and mechanism

M1 used the same slow clock loop to steer SoundTouch `pitch.rate`, bounded to
2000 ppm with a 50 ppm/second slew. After replacing the custom post-capture driver, all
four cases were repeated with standard appsrc and the actual normalized
48 kHz program format:

| Capture error | Jumps over 2 ms | Largest jump (ms) | Largest absolute offset (ms) | Fitted slope (ms/hour) |
| --- | ---: | ---: | ---: | ---: |
| +100 ppm | 8816 | 66.712529 | 82.603225 | 0.120859 |
| -100 ppm | 1774 | 81.756330 | 99.328389 | 0.008748 |
| +550 ppm | 75 | 61.686590 | 86.504296 | 0.089384 |
| -550 ppm | 0 | 0.010796 | 4.193074 | -0.033102 |

Every case completed four simulated hours. Three failed their continuity
limits; M1 is rejected. Smooth rate commands and small fitted slopes do not
establish source-time continuity through pitch on this input. These are PCM
timecode results, not listening results or a physical-device claim.

M2 relabels a normalized 48 kHz input in integer-Hz steps through `capssetter`
and resamples back to 48 kHz. Both factories already ship in the image's
`gstreamer1.0-plugins-good` and base plugin packages; no package is added.
The rate range is 47904 through 48096 Hz. The controller compares elapsed time
from the first delivery with the corresponding delivered frame time, averages
packet jitter over updates and uses a 30-second proportional loop. Integer-Hz
quantization is part of the measured plant, not an assumption of exact ratios.

The compensating resampler keeps its default sinc quality and table policy.
A full-table experiment did not resolve a fixture handoff stall and was not
retained. The acceptance driver now uses the platform's appsrc scheduling
instead of that custom handoff. No deadline or continuity budget is enlarged.
Board CPU, memory and overrun behavior still require qualification.

M2 was selected. Before the resampler change below, the standard-source
run completed four simulated hours for each skew with GStreamer 1.28.9:

| Capture error | Jumps over 2 ms | Largest jump (ms) | Largest absolute offset (ms) | Fitted slope (ms/hour) | Delivered-time/clock difference (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| +100 ppm | 0 | 0.689246 | 6.846901 | 0.071644 | 0.632485 |
| -100 ppm | 0 | 0.689276 | 4.148130 | 0.185554 | 4.122333 |
| +550 ppm | 0 | 0.688923 | 20.570742 | 0.062056 | 15.452601 |
| -550 ppm | 0 | 0.689590 | 28.108812 | 0.069033 | 18.208833 |

The final column independently compares total delivered frame time with the
simulated clock, preventing a periodic timecode from hiding whole-period loss.
All fixed limits pass. The native source-policy, early-packet, initial/rebuilt
source-construction and black-video/silence loss regressions also pass. No
physical or subjective listening result follows from these numbers.

### Rate changes without lost samples [PARTIAL, host only]

M2 first used a second stock `audioresample`. That element drains and resets its
filter at every rate change. The reset drops the audio inside the filter and the
whole-sample position, but keeps the fractional position. Without input
timestamps the drain could not run, and about 33 frames went missing at a time.
That is less than the two millisecond limit above. Local timestamps restored the
drain, but about one frame per change was still lost: 3.02 frames in 10.6 nominal
seconds at -550 ppm, and 4.42 in 20 when the simulated clock changed direction.

The adapter now uses its own in-process element, `cerastreamdriftresample`,
instead of that second `audioresample`. It runs GStreamer's own resampler with
the same method and quality, and keeps its filter through every rate change.
It never bypasses the filter, not even at 48000 Hz. At the end of the stream it
drains once. A discontinuity, flush, stop or new segment starts with an empty
filter. A discontinuity or new segment delivers the held audio first. A rebuilt
source gets its own resampler.

The first `audioresample` used to mistake driver clock drift for a discontinuity.
In the 8 kHz test at 550 ppm that happened about every 57 seconds. The adapter
now removes driver PTS and DTS before normalization. It gives the filter a zero
time origin at each segment or discontinuity so it can drain at end of stream.

At exactly equal rates the native code copies samples instead of filtering them,
which would move the waveform by about 32 frames. The element therefore counts
rates in 1/5000 Hz and runs 48000 one unit slow. Held at 48000 for four hours,
that adds up to about three frames. The controller corrects it with the rest.

The short `continuity` test checks adjacent samples, accumulated phase and the
final waveform against the input. It also compares delivered frames with the
duration implied by each negotiated rate. These are GStreamer 1.28.10 results in
48 kHz frames, against limits of 2, 6, 3 and 3:

| Capture error | Largest jump | Largest phase error | Final position | Missing frames |
| --- | ---: | ---: | ---: | ---: |
| 0 | 0.63944 | 1.18674 | -0.05327 | 0.00000 |
| +550 ppm | 0.63210 | 1.25503 | -0.13420 | 0.18857 |
| -550 ppm | 0.63210 | 1.19174 | -0.06014 | 0.01665 |
| +550 ppm, then reversed | 0.63276 | 1.18959 | -0.05859 | 0.01258 |

A second test crosses 48000 Hz in both directions up to 2,000 times, with steps
of 1 and 96 Hz. After every change the waveform stayed between 32.1 and 33.2
frames behind the input. That is the audio inside the filter plus less than one
frame of rounding, and it did not grow with the number of changes.

At a constant rate the output matches stock `audioresample`. It was identical at
steps of 1 and 3 Hz and differed by less than 0.0000005 at 47904 and 48096 Hz.
Level and aliasing also matched at 48096 Hz for tones at 20 and 23.99 kHz.

The filter always holds back 32 frames, or 0.667 ms. The element reports this in
latency queries. On the test host it used about 15 microseconds of CPU time per
10 ms of audio at 48000 Hz. Stock bypass used 0.5, and stock needs the same 15 at
any other rate. Cost on the boards has not been measured.

After `capssetter` changes the rate, the adapter clears the normalizer's timestamps.
The resampler uses the samples and the negotiated rate, not timestamps.
Program time and offsets follow the frames actually delivered, including the tail.

The four-hour results above predate this element and do not cover it. None of
these results establish what happens on a physical input.

A separate failing-first unit regression established a startup bug: a fixed
packet-availability offset changed the requested rate to 1.00003. Clock
comparison now subtracts the first delivered packet on both sides. An early
synthetic packet and a later packet therefore produce the same rate, without
requiring a negative program timestamp.

The four fixed cases run concurrently inside the test. Only the engine package's
test profile is optimized; debug assertions and overflow checks remain enabled.
Nextest reserves all its slots for this case so other live media tests do not
compete with its workers. Each pipeline must reach EOS and cover the full
simulated horizon. The bus wait checks synthetic-clock progress every 60 seconds.
If progress stops just after a check, the next check can still see progress, so
detection can take up to two intervals after the last clock advance. On a stall,
the test process exits nonzero before attempting to stop the native pipeline.
Nextest retains a 10-minute last-resort kill for hangs outside the bus wait,
including setup and teardown. That cap is more than twice the slowest observed
pass: 277.02 seconds at 40% of one CPU, compared with about 214 seconds hosted.
Other nextest timeouts, retry policies and all acceptance thresholds are unchanged.

## Reproduction and qualification

```sh
cargo test -p cerastream --test alsa_drift -j 8 -- --nocapture
CERASTREAM_ALSA_DRIFT_BASELINE=1 cargo test -p cerastream --test alsa_drift -j 8 four_hour_capture -- --nocapture
cargo test -p cerastream --bin cerastream -j 8 engine::audio::drift_tests -- --nocapture
```

The baseline switch belongs to the host fixture. It disables the adapter and
restores default native skew slaving. This negative probe runs ten simulated
seconds, enough to expose its 100 ms discontinuity, and is expected to fail.
The normal four-skew qualification always runs four simulated hours per case.
The earlier full-horizon baseline observations are retained above. This switch
is not a production fallback or operator setting.
The device-loss regression exercises the real program audio actuator while a
black video source and the system clock continue running.

A separate two-minute +550 ppm case supplies driver-clock timestamps before
normalization. It checks continuity and the 80 ms offset bound without treating
its short startup interval as a four-hour fitted-slope measurement.

The bench must still establish absolute HDMI/USB A/V offset, drift over real
four-hour runs, missing or shortened beeps, capture drops, hotplug and no-signal
boot recovery on both shipped boards and both backends. It must include mixed
HDMI/USB capture, a 44.1 kHz source when available, and Bluetooth on PipeWire.
ALSA Bluetooth support is not expanded. Receiver behavior and audible artifacts
on real program material are also outside this host fixture's proof.
