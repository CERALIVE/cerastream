# Store-and-Forward Design

**Status:** shipped on generic x86 (Tasks 29–32), **re-based onto [ADR-0009](../adr/ADR-0009-transport-survivability.md)'s RAM catch-up ring** (Todo 21). The RK3588 hardware-encoder path is required-but-unrun; Jetson is DEFERRED — not currently planned; see [`hardware-validation.md`](hardware-validation.md).

The appsink keeps producing during an outage. The bounded RAM window helps
the stream return to live but cannot guarantee gapless delivery. The optional
disk tier trades latency for completeness beyond that window. The ring hands
its tail to the engaged spool, and the spool replays before the ring does.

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

The appsink callback does **one** thing: a non-blocking bounded push onto the RAM catch-up ring (`engine/catchup.rs`). It never calls `transport.send`, never observes a transport error, and never returns `FlowError::Error` — so no transport fault can pause the streaming task or kill the pipeline.

`egress_chunk` (`engine/pipeline.rs`) now runs on the **exclusive egress worker** (`engine/egress.rs`), one thread per session that owns all of `transport.send`/`start`/`stop`. Online it does one relaxed `is_engaged()` load and falls through to `transport.send()` unchanged. It never blocks beyond a single synchronous segment write (sub-ms for tens-of-KB chunks to eMMC); the worker is the sole writer, so ordering is trivially correct.

`build_spool()` returns `None` when `enabled = false`, so the flag-off path touches no disk at all.

---

## All-links-down detection and engage

Two conditions can engage a configured disk spool.

**An aged backlog.** In the original ADR-0009 §3.1 and §3.2 runs, sends
continued for about 5.2 s before failing. About 99 % of the bytes accepted
in that interval never reached the receiver. The `SRTO_SNDDATA` alarm
fired at about 450 ms on the §3.5 rig. With a disk spool, the
worker pauses sends and checks once after 1000 ms. It keeps the socket
if the backlog shrank, otherwise it replaces it. The alarm alone does not
engage the spool. The worker moves an aged backlog to disk only when it
exceeds the RAM window, the link is down and reconnect is not terminal.
There is no send timeout:
repeated offers could cause libsrt to drop media already taken off disk.

Without a disk spool the alarm still reports the link down, but sends
continue. A rise in the peer's ACK + NAK count confirms recovery without
rewind. A 250 ms full-buffer timeout retries the same bytes, not the
connection. See [recovery policy](egress-reconnect-recovery.md).

**A failed `transport.send()`.** When one does surface, `egress_chunk`:

1. Calls `DiskSpool::set_engaged(true)`.
2. Diverts that chunk to disk via `DiskSpool::try_spool`.
3. Signals a reconnect.
4. Reports `Absorbed` — the chunk left the ring's responsibility, but **nothing was delivered**, so it is not liveness.

Subsequent chunks route to disk via `try_spool`, which re-checks engagement **under the ring lock** — this closes the race where a concurrent `drain_next` disengages on emptiness and a late `try_spool` would otherwise strand a chunk in a ring nobody drains.

With no spool configured the outcome is `Failed`: the chunk stays **retained in the RAM ring** and is replayed when the reconnect lands. There is no longer a path on which a transport failure reaches the pipeline.

> **The legacy `Err`-to-the-appsink path this replaced is gone, and what it cost is measured, not asserted** (ADR-0009 §2.3): five all-uplinks-down cells at 2 s / 5 s / 15 s on the shipping stack, every one ending the same way — `SRT_ECONNLOST` at 5107–5129 ms, the appsink flow error taking the pipeline down 20–40 ms later (surfacing as `GstAlsaSrc … reason error (-5)` — a *capture* fault for a *transport* outage, which is what §9.4 fixes), **zero** media delivered afterwards, and a watchdog restart 75.6–99.1 s later that came back idle. Outage length did not change the outcome: a 2 s cut and a 15 s cut were byte-identical failures, because healing the uplink is not healing the bond — SRTLA needed ≈ 5.9 s to re-form, past SRT's 5 s peer-idle budget. That is the before-picture this document's design replaces, and ADR-0009 §8.1 is the same board, same rig, measured against the replacement.

---

## Reconnect and bounded FIFO drain

On `ReconnectOutcome::Reconnected`, `reconnect_step` opens a drain session: it sets `Session.draining` and `Session.drain_first_packet = true`, but does **not** disengage the ring yet — the RAM ring keeps handing its tail to the spool in order while the drain catches up.

The **egress worker** replays it, event-driven and **unbounded**. `DRAIN_BATCH_CHUNKS = 256`-per-200 ms-tick is gone, not retuned: it was a pure software ceiling of **13.468 Mbps** (measured, ADR-0009 §3.3) which at a 12 Mbps encode leaves 1.47 Mbps of headroom — 8.16 s of catch-up per second of backlog, a debt the stream can never repay. Removing it is safe only because the replay no longer runs on the supervision thread that pets `WatchdogSec` and observes SIGTERM.

One wall-clock slice (50 ms) bounds how long a replay pass runs before the worker hands the ring's accumulated tail to the spool. It is **not** a chunk budget — nothing inside a slice caps throughput — purely the interleave granularity. Without it, everything encoded during a long replay would sit unsent in the RAM ring and age past its window.

When the ring catches up, `DiskSpool::drain_next` returns `DrainStep::Done` and atomically disengages under the ring lock. Live pass-through resumes immediately.

A mid-drain send failure re-requests a reconnect and leaves the ring engaged; the appsink keeps buffering to the tail. A disk read error drops the ring and resumes live.

---

## Discontinuity handling

The first drained MPEG-TS packet of a drain session has its adaptation-field `discontinuity_indicator` bit set (ISO/IEC 13818-1: byte 3 AFC flags, bit 7). This tells the downstream demuxer to reset its continuity counter across the store-and-forward gap.

The rewrite happens in `drain_step` via `mark_chunk_discontinuous` / `set_discontinuity_indicator` (`engine/types.rs`). It edits the packet bytes directly — never a GStreamer buffer flag. A payload-only packet (no adaptation field) grows one in place. `Session.drain_first_packet` is held across the drain so exactly one packet per drain session is marked; every subsequent replayed packet and the steady-state live path stay byte-for-byte unchanged.

The RAM ring carries the same guarantee independently: a discard or a resume-point rewind raises **one** pending flag, cleared only when the chunk that carried the mark is actually delivered. One contiguous gap is announced exactly once, however many chunks it swallowed, and a mark survives a failed send attempt rather than being lost with it.

A rewind never crosses a chunk the disk tier absorbed (`resume_floor_seq`): that content is the spool's to replay, and re-sending it would duplicate media and announce a second discontinuity for one outage.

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

**Only a successful `transport.send()` — live or replay — records egress liveness. Retained bytes and dropped bytes NEVER do** (ADR-0009 §7).

This inverts the pre-ADR-0009 rule, and deliberately. Counting a spooled chunk as liveness meant that once the bounded reconnect window was exhausted the engine sat *forever* behind a dead transport, still petting `WATCHDOG=1` because retention kept ticking — a zombie with `buffering: true` on the bus and a published error promising a restart that could not happen. Now the exhausted branch latches a terminal flag: the worker stops attempting sends, stops touching liveness, and publishes an honest terminal event, so the stall window runs out and the systemd backstop fires for real. Locked by `reconnect_exhausted_while_engaged`.

During disk replay, the first accepted media send records liveness again.
Without a disk spool, accepted media still counts while the link is reported down.

**Measured on the board with the spool ON** (ADR-0009 §8.1.3, a 200 s all-uplinks-down cell): the spool absorbed 0 → 10.6 MB, `skip_to_live` fired **zero** times (the ring is a hand-off queue while the disk tier is absorbing, so nothing the operator opted to keep was aged out), the link-down log held to **14 lines in 81 s** under the 5 s rate limiter, and the watchdog still killed the process at **+81.1 s**. That last number is the whole point: retention did not buy liveness, so the backstop fired instead of the engine sitting behind a dead transport forever.

---

## IPC telemetry (Task 32)

`buffering_tick` (driven each run-loop iteration; it is the only spool-adjacent tick the supervision loop still runs) publishes a `Status` event on egress state edges. The **RAM ring reports through the same fields** — no new IPC member — so "buffering" means the egress is down or holding an unsent backlog whether or not the disk tier is enabled:

- **Engage** (buffering starts): `buffering: true`, `spooled_bytes`, `data_headroom_bytes`.
- **Drain/recover**: `buffering: false`.
- **Disk warning**: `disk_warning: true` once spool usage crosses `SPOOL_WARN_PERCENT` (80%) of the effective budget.

Events are rate-limited: only edges and a 1 s heartbeat while buffering reach the IPC bus, never every iteration. The four fields are additive optional members of the existing `Status` event (`cerastream-ipc/src/events.rs`, documented in `docs/adr/schema.md` and mirrored by `statusEventSchema` in CeraUI `packages/cerastream`), so existing IPC consumers are unaffected.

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
| RAM catch-up ring (sizing, drop-oldest, skip-to-live, resume floor) | `crates/cerastream/src/engine/catchup.rs` |
| Exclusive egress worker, `EgressHandles`, bounded join | `crates/cerastream/src/engine/egress.rs` |
| `SRTO_SNDDATA` detector, resume point, edge log | `crates/cerastream/src/engine/egress_signals.rs` |
| `egress_chunk`, `EgressOutcome`, `attach_appsink` | `crates/cerastream/src/engine/pipeline.rs` |
| `drain_step`, `buffering_tick`, `build_spool` | `crates/cerastream/src/engine/buffering.rs` |
| `reconnect_step`, `ReconnectArm` | `crates/cerastream/src/engine/transport.rs` |
| `set_discontinuity_indicator`, `mark_chunk_discontinuous` | `crates/cerastream/src/engine/types.rs` |
| `Session.draining`, `Session.drain_first_packet`, `Session.egress` | `crates/cerastream/src/engine.rs` |
| `[spool]` config keys | `crates/cerastream-core/src/config/mod.rs` |
| IPC `Status` event fields | `crates/cerastream-ipc/src/events.rs` |
| Zod mirror | CeraUI `packages/cerastream/src/events.ts` (contract: `docs/adr/schema.md`) |
| End-to-end replay test | `crates/cerastream/tests/store_and_forward.rs` |
| Partition contract (`/data` floor) | `image-building-pipeline/docs/partition-contract.md` |

---

## Anti-patterns

- Don't put the spool inside the GStreamer graph — it must never block upstream capture/encode.
- Don't spool to `/tmp` or memory — segments live on `/data` for durability.
- Don't let the flag-off or online path touch the disk.
- Don't let the appsink callback do anything but push to the ring — no send, no disk write, no `FlowError::Error`. A transport fault must never reach the pipeline.
- Don't call `transport.send`/`start`/`stop` from anywhere but the egress worker. A second caller reintroduces the races ADR-0009 §7 exists to remove, and a blocking `srt_send` on the supervision thread costs ~2.0 s of watchdog ping.
- **Don't reintroduce a per-iteration chunk budget on the replay path.** `DRAIN_BATCH_CHUNKS` is removed, not retuned: any chunks-per-iteration constant re-creates the measured 13.468 Mbps ceiling. A wall-clock interleave slice is not the same thing and is fine.
- Don't count a spooled or dropped chunk as frame liveness. That is precisely how the pre-ADR-0009 zombie survived an exhausted reconnect window forever.
- Don't disengage the ring before the drain catches up — FIFO order must be preserved.
- Don't let the RAM ring age out while the disk tier is absorbing behind it; it is a hand-off queue there, not the last line, and skip-to-live would discard exactly the media the operator opted into keeping.
- Don't claim hardware-encoder paths are validated — they are required-but-unrun.
