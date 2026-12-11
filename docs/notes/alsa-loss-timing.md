# Reported ALSA loss: timestamp model

The source clock supplies capture frame offsets and a negotiated rate. A
forward offset delta counts as loss only with `DISCONT` and comparable
offsets. A stream start, segment, flush or changed sample rate invalidates
that comparison. A same-rate format change does not. Some stock ALSA XRUNs
recover without skipped offsets; elapsed delivery time cannot identify them.

The first captured PCM packet selects the program origin: its program-clock
arrival minus its PCM duration, clamped at zero. This is decided before any
resampler can hold the packet. All output, including an old filter tail,
then uses that origin plus the duration of actual output frames and the sum
of reported losses at or before their media position. No drain or resumed
packet takes a new wall-clock anchor. A real in-place reset can discard PCM
that the same reset would discard in an intact stream, but it cannot erase a
confirmed gap. A replacement adapter starts from a new origin.

The two filters see adjacent delivered PCM on a dense sample timeline, not a
stream discontinuity caused by a reported gap. Capture maintains a separate
ordered record of loss durations at dense frame positions. Output projects
those positions through the resampling ratios and cuts a buffer at a gap
boundary if necessary. Only presentation metadata changes; the loss must not
change the output PCM bytes or frame count relative to an intact control with
the same input payload and external events. The rate estimator uses the program
delivery clock minus confirmed missing time, so reported gaps cannot change
rate commands. The timestamp tolerance is one nanosecond at equal output-frame
positions; positioning a boundary in the resampled stream is quantized to an
output frame.

Why the earlier approaches failed:

- A delivery-time heuristic confused backpressure with frame loss.
- Offset checks without a coordinate lifetime compared different origins,
  while clearing offsets on every CAPS hid real loss during same-rate changes.
- One pending marker tied to a surviving PTS or flag could be overwritten or
  erased when a packet was too small to produce any output before another loss
  or reset.
- An explicit drain ordered the gap but changed the audio. The first output
  could be old PCM emitted on the already-late clock, charging the loss twice.
  The second filter did not drain every old sample without a valid internal
  input PTS. Neither a clock read at output nor a successful segment event is
  proof of when a sample was captured or whether it survived.
