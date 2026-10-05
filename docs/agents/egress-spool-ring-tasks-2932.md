<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## EGRESS SPOOL RING (Tasks 29–32) [EXISTS]

A disk-backed bounded **spool ring** at egress, default **OFF**. It is an
**app-side** ring (`crates/cerastream/src/spool/`), **not** a GStreamer buffer
element — it sits BESIDE the `appsink → transport` path, never inside the
pipeline, so it can never block upstream capture/encode. The egress topology
stays `mpegtsmux → appsink → libsrt FFI` UNCHANGED. Task 29 shipped the seam,
Task 30 the discontinuity rewrite, **Task 31 the all-links-down engage + drain
coordination**, **Task 32 the buffering `Status` event + disk-usage telemetry**
(below).

- **Flag + keys** (`[spool]` in `crates/cerastream-core/src/config/mod.rs`):
  `enabled` (default `false`), `max_bytes` (default `1073741824` = 1 GiB =
  `SPOOL_MAX_BYTES`), `data_reserve_bytes` (default `536870912` = 512 MiB =
  `SPOOL_DATA_RESERVE_BYTES`), `dir` (default `/data/ceralive/spool`). Legacy-INI
  migration parity in `config/ini.rs`.
- **Effective budget** = `min(max_bytes, free(dir) − data_reserve_bytes)`, read
  live via a `statvfs` free-space probe (injectable for tests). `0` ⇒ the
  reserve is breached (low-space).
- **Producer seam** (`egress_chunk` in `crates/cerastream/src/engine/pipeline.rs`,
  called by `attach_appsink`): the appsink hands every encoded chunk here. Online (or no
  spool — `build_spool()` returns `None` when `!enabled`, so the path is
  byte-identical to a build without it) it is one relaxed `is_engaged()` load then
  the unchanged `transport.send()`. The callback NEVER blocks beyond a single
  synchronous segment write (sub-ms for tens-of-KB chunks to eMMC; not threaded
  off because the GStreamer streaming thread is the sole writer ⇒ ordering is
  trivially correct).
- **All-links-down detection** — when the live `transport.send()` fails (blocking
  socket ⇒ a broken link, not backpressure), `egress_chunk` **engages** the ring
  (`set_engaged(true)`), diverts THAT chunk to `/data`, signals the supervisor to
  reconnect, and returns `Ok` so the pipeline stays alive. Subsequent chunks route
  to disk via `DiskSpool::try_spool` (which re-checks engagement UNDER the ring
  lock, closing the append-vs-drain-disengage race). With no spool configured the
  legacy reconnect-and-error path is kept (return `Err`).
- **Reconnect → bounded FIFO drain** — `reconnect_tick`'s
  `ReconnectOutcome::Reconnected` arm opens a *drain session* (sets
  `Session.draining`, does NOT disengage yet so the appsink keeps buffering to the
  tail in order). The supervision loop's `drain_tick` then replays the ring FIFO
  to the transport in **bounded batches** (`DRAIN_BATCH_CHUNKS` = 256 per run-loop
  iteration) so a big flush never starves the watchdog ping or SIGTERM handling.
  When the ring catches up, `DiskSpool::drain_next` disengages **atomically under
  the ring lock** (`DrainStep::Done`) and live pass-through resumes. A mid-drain
  send failure re-requests a reconnect and leaves the (still-engaged) ring
  buffering; a disk read error drops the ring and resumes live.
- **Watchdog** — while buffering, `egress_chunk` records a frame-liveness tick on
  every spooled chunk, so `watchdog_healthy()` reads "alive, just buffering" and
  the ping keeps flowing; only a true frame stall (no egress at all) lets liveness
  lapse and withholds the ping (the systemd-watchdog liveness contract is intact).
- **Buffering `Status` event + disk-usage telemetry (Task 32)** — `buffering_tick`
  (driven each run-loop iteration alongside `drain_tick`) publishes a `Status`
  event over the IPC event bus on a spool state edge: engage (buffering starts) →
  `buffering: true` with `spooled_bytes` + `data_headroom_bytes`; drain/recover →
  `buffering: false`; plus a `disk_warning` flag once spool usage crosses
  `SPOOL_WARN_PERCENT` (80%) of the effective budget. It is **rate-limited** — only
  edges and a 1 s heartbeat while buffering reach the bus (the SRT-stats cadence),
  never every iteration (`BufferingState` holds the last-published snapshot). The
  IPC contract is **additive**: the four fields are new optional members of the
  existing `Status` event (`Event::status`/`Event::buffering_status` in
  `cerastream-ipc`, mirrored in the `statusEventSchema` Zod), so existing
  `@ceralive/cerastream` consumers are unaffected.
- **LOW-SPACE** (`free(dir) < data_reserve_bytes` ⇒ budget `0`): `try_spool`
  returns `DroppedLowSpace` (drop incoming, producer never blocks); the ring keeps
  draining.
- **Bounded ring / drop-oldest**: fixed-size segment files (`SEGMENT_BYTES` =
  4 MiB) with an in-memory index; at budget the oldest segment is evicted (ring
  overwrite, never blocks the producer). Each record is a `u32`-LE length prefix +
  chunk, so a drained record replays buffer-for-buffer identical to the live
  appsink output.
- **Discontinuity flag on the replay seam (Task 30)** — `drain_tick` rewrites the
  MPEG-TS adaptation-field `discontinuity_indicator` (ISO/IEC 13818-1: byte 3 AFC
  bits, adaptation-field flags bit 7) on EXACTLY the first drained TS packet of a
  session — by editing the packet bytes (`set_discontinuity_indicator` /
  `mark_chunk_discontinuous`), never a GStreamer buffer flag. A payload-only
  packet grows an adaptation field in place; a `Session.drain_first_packet` flag
  (held across the multi-tick drain) guarantees every subsequent replayed packet,
  and the steady-state live path, stays byte-for-byte unchanged.
- **Cannot fill `/data`**: 1 GiB ring + 512 MiB reserve against the 2048 MiB
  `/data` floor (`image-building-pipeline/docs/partition-contract.md`).
- **`libc`** is added to the bin (`statvfs(3)` only, libc-only like `sd-notify`,
  so it still cross-compiles to the aarch64 image).

Anti-patterns: don't put the spool in the GStreamer graph (it must never block
upstream); don't spool to `/tmp` or memory (segments live on `/data`); don't let
the flag-OFF/online path touch the disk; don't thread the appsink disk write off
or block the streaming thread beyond one synchronous write; don't drain the whole
ring inline in `reconnect_tick` (that would starve the watchdog — use the bounded
`drain_tick`); don't disengage the ring before the drain catches up (FIFO order).

