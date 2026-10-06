<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## ROLE IN THE GROUP

The sole streaming engine (Rust); it replaced the C `ceracoder`, fully retired 2026-06-11. Captures → encodes → ships
MPEG-TS over a bonded SRT path. Runs as `cerastream.service`; driven by CeraUI over a
JSON-RPC/UDS control plane. **Private repo** (`CERALIVE/cerastream`), canonical branch
`main`.

**Depends on (at maturity):** GStreamer 1.0 (`gstreamer-rs`), checksum-pinned
`libsrt1.5-ceralive` (`pkg-config srt`, SONAME `libsrt.so.1.5`, hand-rolled `bindgen`
FFI — ADR-0001),
`fallbackswitch` (gst-plugins-rs).
**Consumed by:** CeraUI backend via the npm package `@ceralive/cerastream` — **NOT** a
sibling `link:` (deliberate break from the ceracoder/srtla pattern; ARCHITECTURE §7).

> **Status:** first boot (Task 29). All six crates are filled in and wired: the
> `cerastream` bin now implements `cerastream-ipc::EngineControl` (`src/engine.rs`),
> composing the live program graph — `videotestsrc` legs → `fallbackswitch` →
> HAL-selected encoder → `mpegtsmux` → `appsink` → `dyn Transport` (libsrt FFI) — with
> the 20 ms bitrate loop and the JSON-RPC control plane. The end-to-end lifecycle test
> (`tests/e2e_stream.rs`) streams real SRT into `srt-live-transmit` for 60 s with a live
> bitrate change and an A→B input switch, then exits clean with an ffprobe-clean file; a
> companion crash-restart test (`tests/crash_restart.rs`) proves a `kill -9` stale socket
> is cleared on restart. Generic (x264enc) profile is the validated path; hardware
> encoders + real capture sources plug
> in behind the same HAL / `SwitchEngine` / `fallbackswitch` seams.

