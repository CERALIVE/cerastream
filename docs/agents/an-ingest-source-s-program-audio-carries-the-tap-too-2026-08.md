<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## AN INGEST SOURCE'S PROGRAM AUDIO CARRIES THE TAP TOO (2026-08-30) [EXISTS]

Since CERALIVE/CeraUI#812 this describes RTMP only. SRT audio feeds a silence-backed
switch that exists from the start, so it runs through the shared tail and its tap.

ADR-0007 §13 put ONE `level` tap on the shared program-audio tail so every shape is
metered by exactly one element. An RTMP/SRT ingest never reaches that tail: its audio
arrives already muxed, so `build_program_audio_branch` returns `Ok((None, None))` for
`AudioPlan::NetworkEmbedded` and `network::attach_embedded_audio` splices its own
chain lazily on `pad-added`. That chain had no tap, and the consequence was total:

- `meter_mode_for` resolves an ingest start to `MeterMode::ProgramAudio`, which
  `takes_the_lease()`, so `begin_stream` RELEASES the idle sidecar for the session;
- nothing then posted `level` element messages, so `bus_loop` never fed
  `StreamingLevelTap` and `audio_meter_tick` had nothing to drain.

Sidecar released, program tap absent: **zero `audio-level` frames for the entire
session**. Board-measured on a Rock 5B+ 2026-08-30, 3× RTMP + 1× SRT — with a real
`ffmpeg` publisher connected and `rkvenc0` busy at ~1 Mbps, the browser's frame
counter froze for the whole 60 s window and resumed the instant the stream stopped.
Not a §13 regression: the tail was always correct, and this shape was never on it.

`attach_embedded_audio` now carries the same tap, from the same factory
(`audio::make_program_level`, widened to `pub(super)` — one spelling, so the two
shapes cannot drift into metering under different names or cadences), spliced
`capsfilter → level → encoder` so it meters the audio actually being encoded. It
cannot reuse `build_program_audio_tail`: that builder adds elements to a pipeline
still being assembled, while this chain must `sync_state_with_parent` each element
into an already-PLAYING pipeline.

`every_program_audio_shape_carries_the_meter_level_tap` now iterates
`["device", "silence", "embedded"]` and additionally asserts the tap is LINKED on
both pads — an orphaned `level` is parented, correctly named, and meters nothing, so
element presence alone was never the property worth pinning. Both mutations fail it.

**The ADR-0007 §13 `STREAMING_LEVEL_TIMEOUT` (2 s) `unavailable` did not fire either**,
so the operator got no frame at all rather than an honest "no audio here". That is a
separate gap in the timeout's own arming and is NOT fixed here; with the tap in place
it is no longer on the path an ingest stream takes.

