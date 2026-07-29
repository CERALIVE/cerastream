# Store-and-Forward Design

**Status:** shipped on generic x86 (Tasks 29–32). The RK3588 hardware-encoder path is required-but-unrun; Jetson is DEFERRED — not currently planned; see [`hardware-validation.md`](hardware-validation.md).

---

## What it is

A disk-backed bounded ring that sits beside the `appsink → transport` egress path. When all network links are down, encoded MPEG-TS chunks are written to `/data` instead of being dropped. When connectivity returns, the ring drains back to the transport in FIFO order and live pass-through resumes.

The ring is **off by default**. With the flag off, the live path is byte-identical to a build without it.

---

## Attach point

The ring is **app-side** — plain file I/O in `crates/cerastream/src/spool/`. It is not a GStreamer buffer element and never sits inside the pipeline graph. The egress topology stays:

```
mpegtsmux → appsink → libsrt FFI
```

The appsink callback calls `egress_chunk` (`crates/cerastream/src/engine.rs`). Online, `egress_chunk` does one relaxed `is_engaged()` load and falls through to `transport.send()` unchanged. The callback never blocks beyond a single synchronous segment write (sub-ms for tens-of-KB chunks to eMMC); the GStreamer streaming thread is the sole writer, so ordering is trivially correct without a separate thread.

`build_spool()` returns `None` when `enabled = false`, so the flag-off path touches no disk at all.

---

## All-links-down detection and engage

When `transport.send()` fails (a blocking socket returning an error, not backpressure), `egress_chunk`:

1. Calls `DiskSpool::set_engaged(true)`.
2. Diverts that chunk to disk via `DiskSpool::try_spool`.
3. Signals the supervisor to reconnect.
4. Returns `Ok` so the pipeline stays alive and keeps recording.

Subsequent chunks route to disk via `try_spool`, which re-checks engagement **under the ring lock** — this closes the race where a concurrent `drain_next` disengages on emptiness and a late `try_spool` would otherwise strand a chunk in a ring nobody drains.

With no spool configured, the legacy path is kept: `egress_chunk` returns `Err` and the watchdog/systemd restart path takes over.

> **Superseded by [ADR-0009](../adr/ADR-0009-transport-survivability.md) (design accepted, implementation pending).** ADR-0009 makes survivability unconditional — the appsink never returns `FlowError::Error` for a transport fault — and puts a bounded RAM catch-up ring in front of this disk spool. The disk spool stays **opt-in and off by default**, and sits **behind** the RAM ring: the ring is the first line (seconds, in memory, to return to live without a hole), the spool is what absorbs an outage longer than the ring's window for operators who have chosen completeness over liveness. The measurements behind that decision — including that `transport.send()` does not fail for ~5.2 s after all links drop, so this "legacy path" does not even engage for a short outage — are in ADR-0009 §3. **What that legacy path costs when it *does* engage is now measured on the board** (ADR-0009 §2.3): five all-uplinks-down cells at 2 s / 5 s / 15 s on the shipping stack, and every one of them ends the same way — `SRT_ECONNLOST` at 5107–5129 ms, the appsink flow error taking the pipeline down 20–40 ms later (surfacing as `GstAlsaSrc … reason error (-5)`), **zero** media delivered afterwards, and a watchdog restart 75.6–99.1 s later that comes back idle. Outage length does not change the outcome. The watchdog contract below is preserved unchanged: only a successful `transport.send()` records egress liveness.

---

## Reconnect and bounded FIFO drain

On `ReconnectOutcome::Reconnected`, `reconnect_tick` opens a drain session: it sets `Session.draining` and `Session.drain_first_packet = true`, but does **not** disengage the ring yet — the appsink keeps buffering to the tail in order while the drain catches up.

The run loop calls `drain_tick` each iteration. `drain_tick` replays the ring FIFO to the transport in **bounded batches** (`DRAIN_BATCH_CHUNKS` = 256 chunks per iteration) so a large backlog never starves the watchdog ping or SIGTERM handling.

When the ring catches up, `DiskSpool::drain_next` returns `DrainStep::Done` and atomically disengages under the ring lock. Live pass-through resumes immediately.

A mid-drain send failure re-requests a reconnect and leaves the ring engaged; the appsink keeps buffering to the tail. A disk read error drops the ring and resumes live.

---

## Discontinuity handling

The first drained MPEG-TS packet of a drain session has its adaptation-field `discontinuity_indicator` bit set (ISO/IEC 13818-1: byte 3 AFC flags, bit 7). This tells the downstream demuxer to reset its continuity counter across the store-and-forward gap.

The rewrite happens in `drain_tick` via `mark_chunk_discontinuous` / `set_discontinuity_indicator` (`engine.rs`). It edits the packet bytes directly — never a GStreamer buffer flag. A payload-only packet (no adaptation field) grows one in place. `Session.drain_first_packet` is held across the multi-tick drain so exactly one packet per drain session is marked; every subsequent replayed packet and the steady-state live path stay byte-for-byte unchanged.

---

## `/data` bounds

Two limits bound disk use:

| Constant | Default | Meaning |
|----------|---------|---------|
| `SPOOL_MAX_BYTES` | 1 GiB (`1073741824`) | Ring capacity ceiling |
| `SPOOL_DATA_RESERVE_BYTES` | 512 MiB (`536870912`) | Hard `/data` floor the ring never crosses |

**Effective budget** = `min(max_bytes, free(dir) − data_reserve_bytes)`, probed live via `statvfs(3)` on each write. The probe is injectable for tests.

**Low-space** (`free(dir) < data_reserve_bytes` → budget 0): `try_spool` returns `DroppedLowSpace` — incoming chunks are dropped, the producer never blocks, and the ring keeps draining. The ring provably cannot fill the partition: 1 GiB ring + 512 MiB reserve against the 2048 MiB `/data` floor defined in `image-building-pipeline/docs/partition-contract.md`.

**Drop-oldest ring overwrite**: segments are fixed-size files (`SEGMENT_BYTES` = 4 MiB). At budget, the oldest segment is evicted first. A single chunk larger than the entire budget is dropped rather than wiping the ring for one record (`DroppedTooLarge`). Each record is a `u32`-LE length prefix + chunk, so a drained record replays buffer-for-buffer identical to the live appsink output.

Stale `.seg` files from a previous session are cleared on `Ring::open` — the spool is a live buffer, not a cross-restart archive.

---

## Config flag

Under `[spool]` in the TOML config (defaults shown):

```toml
[spool]
enabled = false              # OFF by default — zero impact on the live path
max_bytes = 1073741824       # 1 GiB ring budget
data_reserve_bytes = 536870912  # 512 MiB /data floor
dir = "/data/ceralive/spool"
```

Legacy INI migration parity is in `config/ini.rs`. The `check-config` subcommand validates the spool section along with the rest of the config.

---

## Watchdog contract

While buffering, `egress_chunk` records a frame-liveness tick on every spooled chunk. `watchdog_healthy()` reads "alive, just buffering" and the `WATCHDOG=1` ping keeps flowing. Only a true frame stall — no egress at all — lets liveness lapse and withholds the ping, triggering the systemd restart backstop. The supervision contract is intact during a network outage.

---

## IPC telemetry (Task 32)

`buffering_tick` (driven each run-loop iteration alongside `drain_tick`) publishes a `Status` event on spool state edges:

- **Engage** (buffering starts): `buffering: true`, `spooled_bytes`, `data_headroom_bytes`.
- **Drain/recover**: `buffering: false`.
- **Disk warning**: `disk_warning: true` once spool usage crosses `SPOOL_WARN_PERCENT` (80%) of the effective budget.

Events are rate-limited: only edges and a 1 s heartbeat while buffering reach the IPC bus, never every iteration. The four fields are additive optional members of the existing `Status` event (`cerastream-ipc/src/events.rs`, mirrored in the `statusEventSchema` Zod in `bindings/typescript/src/events.ts`), so existing `@ceralive/cerastream` consumers are unaffected.

CeraUI reads these fields to drive the buffering indicator in the stream status panel (Task 34).

---

## Replay validation

**Generic x86 (software encode, `x264enc`):** validated end-to-end with a byte-level assertion test at `crates/cerastream/tests/store_and_forward.rs`. The test simulates a network outage, verifies chunks land on disk, reconnects, and asserts the drained stream is byte-identical to what the appsink produced — with the discontinuity bit set on exactly the first replayed packet. 57 unit tests in the spool module also pass.

**Hardware-encoder paths (RK3588 mpp; Jetson DEFERRED — not currently planned):** required-but-unrun. The spool ring is encoder-agnostic (it operates on raw MPEG-TS bytes after `mpegtsmux`), so there is no architectural reason to expect a difference. Validation is hardware-gated for shipping boards; see [`hardware-validation.md`](hardware-validation.md) for the runbook.

---

## Source map

| Concern | Location |
|---------|----------|
| `DiskSpool` API, budget, free-space probe | `crates/cerastream/src/spool/mod.rs` |
| Segment-file ring mechanics (append/drain/evict) | `crates/cerastream/src/spool/ring.rs` |
| `egress_chunk`, `build_spool`, `attach_appsink` | `crates/cerastream/src/engine.rs` |
| `drain_tick`, `reconnect_tick`, `buffering_tick` | `crates/cerastream/src/engine.rs` |
| `set_discontinuity_indicator`, `mark_chunk_discontinuous` | `crates/cerastream/src/engine.rs` |
| `Session.draining`, `Session.drain_first_packet` | `crates/cerastream/src/engine.rs` |
| `[spool]` config keys | `crates/cerastream-core/src/config/mod.rs` |
| IPC `Status` event fields | `crates/cerastream-ipc/src/events.rs` |
| Zod mirror | `bindings/typescript/src/events.ts` |
| End-to-end replay test | `crates/cerastream/tests/store_and_forward.rs` |
| Partition contract (`/data` floor) | `image-building-pipeline/docs/partition-contract.md` |

---

## Anti-patterns

- Don't put the spool inside the GStreamer graph — it must never block upstream capture/encode.
- Don't spool to `/tmp` or memory — segments live on `/data` for durability.
- Don't let the flag-off or online path touch the disk.
- Don't thread the appsink disk write off or block the streaming thread beyond one synchronous write.
- Don't drain the whole ring inline in `reconnect_tick` — that would starve the watchdog. Use the bounded `drain_tick`.
- Don't disengage the ring before the drain catches up — FIFO order must be preserved.
- Don't claim hardware-encoder paths are validated — they are required-but-unrun.
