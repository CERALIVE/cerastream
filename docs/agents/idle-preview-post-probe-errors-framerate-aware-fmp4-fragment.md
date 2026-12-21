<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## IDLE PREVIEW: POST-PROBE ERRORS + FRAMERATE-AWARE fMP4 FRAGMENTS (2026-07-30) [EXISTS]

Two residual preview defects, both in `engine/preview_publish.rs`.

### `play_bounded` only watches its own window

`IdlePreviewPipeline::play_bounded` drains the bus for errors inside
`IDLE_PLAY_PROBE` (1.5 s) and then returns. Nothing watched the bus afterwards, so
a capture that opened cleanly and died a second later — a mid-preview unplug, a
decoder blow-up — left the client on a feed that simply STOPPED: no log line, no
`preview-error`, an endless "Connecting…" with the engine believing the pipeline
was healthy.

`watch_post_probe_errors` now installs a bus **sync handler** on a pipeline the
probe declared PLAYING. Each error is logged and republished as
`PreviewEvent::SourceFailed(PreviewSourceFailure)` — the SAME typed vocabulary
activation already fails with (`{"type":"preview-error","reason":…}`), classified
the same way (`ResourceError::Busy` ⇒ `device-busy`, else `pipeline-failed`), so
CeraUI needed no new case. Every tier receives the failure on every profile.
WebRTC also detaches media and keeps only the
[control socket](../notes/webrtc-remote-preview.md#a-preview-source-failure-ends-webrtc-media).
A sync handler,
not a bus-watch thread, because the idle pipeline is rebuilt on every consumer
connect/disconnect and the handler dies with the bus. It returns `Pass`, leaving
the message queued exactly as before.

### The MSE fragment boundary was a frame COUNT, not a duration

The MSE muxer is fed a synthetic timeline because idle decode PTS are absent or
non-monotonic (`mppjpegdec` "cannot generate pts") and mp4mux's aggregator stalls
on those. That mechanism is correct and stays. Its STEP was the bug: a fixed
`33_333 µs` regardless of the real source rate, which made `mp4mux`'s media-time
`fragment-duration=250` resolve to exactly 7.5 access units for EVERY source:

| source rate | units per fragment | wall-clock wait (before) | after |
|---|---|---|---|
| 30 fps (Osmo) | 7.5 | ~250 ms | ~250 ms |
| 60 fps (HDMI-RX) | 7.5 | **~125 ms** | ~250 ms |

`mse_frame_step_us` now derives the step from the framerate negotiated on the
preview appsink's caps — `1e6 × den / num`, rounded, latched off the first sample
— so synthetic media time tracks wall clock and a fragment's wall-clock span is
framerate-independent. A source that negotiates no framerate keeps the historical
30 fps step, so the change can only improve on prior behavior.
`preview_sink_caps_carry_the_negotiated_framerate` proves a real spliced leg does
publish `framerate` on those caps — without it every source would silently take
the fallback and nothing would change on the board.

That clock belongs to one muxer. A viewer can outlive it. For the separate
per-viewer decode clock across live and idle rebuilds, see
[MSE playback](../PREVIEW.md).

