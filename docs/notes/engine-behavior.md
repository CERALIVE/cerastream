# Engine behavior summaries

These summaries moved here from the former top-level README. Each one either
had no link of its own or linked only to a dated history note, which stays
unchanged. Summaries that link a living doc moved into that doc instead, under
its "Summary from the former README" section.

After a libuvc release, the barrier's identity-matched node is carried into the
actual rebuild. Runtime, known-good and explicit operator selections use its
discovery-derived ID before `applied` is emitted; an automatic operator selection
remains omitted. Pure executor tests cover renumbering, an unchanged node and
barrier failures without opening media or running native teardown.

Known-good proposals retain the selected camera's USB identity through
confirmation. A successful barrier relocates the confirmed rollback address only
when that identity matches; a camera that merely reused the old path is unchanged.
If the candidate fails, rollback restores the matching camera at its fresh node
and accepts the corresponding explicit selection before reporting `reverted`.

Apply Now keeps the stream's live bitrate bounds, failover policy and audio
adjustments. If Apply fails, rollback restores the proven capture configuration
with those live settings, and with the camera that was on air, even after a live
switch away from the camera that configuration was proven on. Source-fixed and refused bitrate requests do not
change what the next rebuild uses. If a live write succeeds during Apply, Apply
does not overwrite it, even when it repeats the previous value.
Camera recovery also keeps changes applied to the outgoing graph before it
retires. A reload waiting to save an audio backend cannot retune a new stream
that started while the reload was waiting.

**Losing a camera mid-stream no longer stops the stream (2026-09-23, host-verified).**
If every real camera drops out during a live session, the engine switches to a
black frame and keeps the SRT stream and any recording alive at a low bitrate
instead of raising an error or restarting into idle. It never substitutes a
test pattern. Status reports `capture.state = standby` and the moment any camera
comes back the picture returns. A camera that is slow to return is no longer
written off after five quick retries: the engine keeps probing on a slowing
schedule (2, 4, 8, 16, then every 30 seconds) for the whole session, and a real
replug restarts the quick retries. The camera you chose is put back on air only
after it has been stable for three seconds, so a flapping cable cannot make the
picture flicker between sources. Starting a stream with no working camera still
fails with a typed error; this changes what happens after the stream is up.

Returned capture chains start their consumers before their live source. Starting
the source first could pause it permanently on an inactive downstream pad while
status already reported recovery. A synthetic host regression forces that
scheduling order and requires a frame from the returned leg; see the
[live rebind startup contract](../agents/capture-leg-bus-errors-post-splice-degrade-2026-07-27.md#live-rebind-startup-order-2026-11-13-exists).

The sole streaming engine (Rust). It replaced the legacy C `ceracoder`, which was fully retired on 2026-06-11 (repo retained on GitHub for history). It captures video,
encodes it, and ships an MPEG-TS stream off the device over a bonded SRT path. It
runs as a long-lived `systemd` service (`cerastream.service`) and is driven by
CeraUI's backend over a structured JSON-RPC control plane.

ADR-0009 link-drill numbers are fixture-bound measurements, not universal
symmetric percentage targets. The [September Rock recovery analysis](transport-drill-20260919.md)
separates the clean packet-arrival floor, existing skip-to-live journal events,
and the watchdog's last-ping-relative deadline. It changes no runtime policy and
does not grant the convergence plan a timing PASS.

> **Status:** first boot (Task 29). All six engine crates are wired: the `cerastream` bin
> implements `cerastream-ipc::EngineControl` (`src/engine.rs`), composing the live
> program graph (`videotestsrc` legs → `fallbackswitch` → HAL encoder → `mpegtsmux` →
> `appsink` → `dyn Transport`/libsrt FFI) with the 20 ms bitrate loop and the JSON-RPC
> control plane. An end-to-end lifecycle test streams real SRT into `srt-live-transmit`
> for 60 s with a live bitrate change and an A→B input switch, exiting clean with an
> ffprobe-clean file. See `crates/cerastream/src/engine.rs` and `tests/e2e_stream.rs`.

Engine `2026.9.4` combines the canonical `gstreamer1.0-libuvcsrc` dependency
correction (#168) with honest forced-IDR event delivery and acceptance (#169).
Bindings `2026.9.7` corrected the `2026.9.6` validator that rejected
`applied:false`. Schema `0.18.0` was unchanged.
