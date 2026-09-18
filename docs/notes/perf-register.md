# Bottleneck profiling register (E7)

Profiling of the six pre-identified engine bottleneck candidates on the RK3588
board while streaming, plus the one fix a measurement justified. Method, per-candidate
verdict, and before/after numbers.

## How this was measured

The RK3588 board (`cerastream 2026.7.2`, kernel `6.1.115-vendor-rk35xx`, 8-core) has
**no `perf`, `flamegraph`, `pidstat`, `strace`, or `tokio-console`** — only `top` and
`perl`. Profiling therefore used **per-thread CPU attribution from `/proc`**: read
`utime + stime` (`/proc/<pid>/task/<tid>/stat` fields 14+15) and the thread name
(`.../comm`) at two points across a 30 s window and compute each thread's CPU% =
`Δticks / (HZ · window) · 100`. This attributes CPU to the exact code path each thread
runs (encoder, appsink, supervision), which is what a bottleneck register needs.

Workload: the deterministic `test` source (`videotestsrc` → H.264 → `mpegtsmux` →
program appsink → SRT), the same hardware-independent path Todo 5 baselined. Egress is
an on-board `srt-live-transmit` SRT-listener rig on loopback. The engine **always
splices and pumps the preview leg for the whole stream** (`engine/build.rs`), so the
preview appsink candidates run during this workload even with no preview client.

> **Board note — the "SRT reason-16" blocker was a rig bug, not a libsrt fault.** Todo 9
> recorded `SRT connect failed (reason 16)` (TIMEOUT) on stream start and flagged it as a
> possible libsrt-1.5.6 handshake regression that could block this todo's live profiling.
> Root cause found here: the egress rig used `srt-live-transmit … "file:///dev/null"`, and
> the board's `srt-live-transmit 1.5.6` build rejects `file://` targets ("Unsupported
> target type") — so the listener never bound and the engine's connect timed out. Switching
> the rig sink to `udp://127.0.0.1:9999` binds cleanly and the stream reaches PLAYING at
> ~155 ms (right at Todo 5's 154 ms). Live board profiling was therefore **not blocked**.

## Steady-state thread profile (test source, 30 s, no preview client)

| thread (`comm`)      | CPU%   | what it runs                                             |
|----------------------|--------|---------------------------------------------------------|
| `videotestsrc36/37`  | 20.8%  | synthetic pattern generation (absent on real capture)   |
| `venc_bps:src`       | 2.53%  | MPP **hardware** H.265 encoder src pad                   |
| `queue73/74/76:src`  | 2.83%  | inter-element queues                                     |
| `mpp_h265e_*`        | 0.53%  | MPP encoder worker                                       |
| `mux:src`            | 0.43%  | `mpegtsmux` → **program appsink egress** (`egress_chunk`)|
| `SRT:SndQ/RcvQ`      | 0.83%  | SRT transport                                            |
| `audiotestsrc`       | 0.23%  | silence audio leg                                        |
| `tokio-rt-worker`    | 0.20%  | **all** async supervision (engine lock, bitrate loop, ticks) |
| preview appsink      | <0.05% | preview H.264 pump incl. the `to_vec()` copies          |
| **process total**    | 28.5%  |                                                          |

The board is dominated by source synthesis + the hardware encoder. None of the six
candidates is a CPU hot spot: the per-frame ones are ≤0.5% and the conditional ones are
cold in steady state.

## Candidate register

### 1. appsink `to_vec()` copies — FIX APPLIED (measured allocation win)

The **program** appsink (`engine/pipeline.rs:118`) already passes the mapped slice
straight to `egress_chunk` — no `to_vec`, nothing to fix. The two `to_vec()` copies live
in the **preview** appsink (`engine/preview_publish.rs`): the MSE-muxer copy (line 66,
idle-preview only) and the per-frame `PreviewEvent::Au` copy (line 74).

**Measurement.** The `Au` copy fires **per preview frame during any active stream** — the
preview leg is always spliced and pumped, and the copy happens *before* the broadcast
send, so it runs even when **no client is watching** (the common device case: streaming to
the cloud, nobody on the on-device preview). On the board it is <0.05% CPU (not a CPU hot
spot) but it is a real per-frame heap allocation: a counting-allocator microbench of the
copy path at 1080p30 (~22 KB AU) measures **900 allocations / ~19.8 MB / ~644 KB·s⁻¹** on
the no-watcher path.

**Verdict: not CPU-hot, but a wasted per-frame allocation on the no-watcher path.**

**Fix.** Gate the copy on an actual consumer: skip the buffer map + `to_vec` when there is
no MSE muxer leg **and** `publisher.receiver_count() == 0`. Behaviour-identical for
subscribers (`broadcast::send` already dropped the AU with zero receivers), so nothing a
client observes changes — it just elides the copy when nobody is listening.

| metric (no watcher, 30 s @ 30 fps) | before | after |
|-----------------------------------|--------|-------|
| preview AU copies                 | 900    | **0** |
| heap allocations                  | 900    | **0** |
| bytes copied                      | 19.8 MB| **0** |
| bytes/s eliminated                | —      | ~644 KB/s |

With a subscriber present the copy count is unchanged (900/900). Red→green proof and the
byte-identical-delivery test are in `engine/preview_publish.rs` tests; board baseline
(CPU%/RSS/time-to-PLAYING) shows no regression (see the task-12 evidence).

### 2. `Fmp4Segmenter` mutex in callback — demand-gated

`engine/preview_publish.rs:97` — a `std::sync::Mutex<Fmp4Segmenter>` locked inside the MSE
appsink callback (`publisher.send` held under the lock). A live session now installs a
one-shot factory rather than creating the `appsrc → h264parse → mp4mux → appsink` sidecar
at session start. The first MSE WebSocket consumer realizes it; WebCodecs-only and
no-preview sessions create no muxer. Once requested, the muxer and its one-shot init stay
session-owned so MSE rejoins remain valid, then finalize with the session. The callback is
single-producer (one gst streaming thread), so its mutex is uncontended by construction.

### 3. spool mutex + sync IO — not-hot (cold in steady state)

`spool/mod.rs` — a `parking_lot::Mutex<Ring>` with blocking segment-file writes/reads held
under the lock. But `egress_chunk` only touches the spool **when it is engaged** (all links
down): the fast path is a single relaxed `AtomicBool` load, and `try_spool` re-checks
engagement and early-returns `Ok(None)` before doing any IO. During normal streaming the
transport is up, the ring is never engaged, and no lock or file IO is taken — pinned by the
existing `online_bypass_keeps_ring_empty_with_negligible_overhead` test. When engaged
(an outage), synchronous disk IO **is** the intended durability cost, and the single
gst-streaming-thread writer keeps ordering trivially correct. **Not-hot in steady state; no
fix.**

### 4. engine-wide lock fan-in — not-hot

`engine.rs` — `parking_lot::Mutex<Inner>` with 20 production lock sites. Every one is on a
control or supervision path (start/stop, `set_bitrate`, `switch_*`, reconnect/drain/liveness
ticks); **no per-frame callback locks `inner`** — the program appsink uses the transport,
liveness, and (only-if-engaged) spool handles instead. On the board all of this async
supervision rolls into `tokio-rt-worker` at **0.20%** total CPU. **Not-hot; no fix.**

### 5. 2 ms poll loops — not-hot (cold: manual-switch only, bounded ≤500 ms)

`engine/pipeline.rs:189` `wait_switch_gap` sleeps 2 ms in a loop **only after a
`switch-input` request**, bounded by a 500 ms deadline, to report the switch gap before the
IPC reply returns. It does not run during steady streaming. The only other 2 ms sleep is in
a `#[ignore]`d transport cadence test (`cerastream-transport/src/srt_transport.rs`), not
production. The main run loop is 200 ms and the bitrate loop 20 ms — neither ≤5 ms.
**Cold; no fix** (converting a briefly-run, operator-triggered, already-bounded poll to a
condvar would add complexity for no measured win).

### 6. pad-probe metric locks — not-hot

The engine program path installs **one** per-video-buffer probe:
`engine/pipeline.rs:84` `attach_switch_metrics` (`parking_lot::Mutex<SwitchMetrics>`) — a
lock, one `Instant::now()`, two field writes, no allocation, no syscall. It runs on the
switcher src thread (which feeds the encoder) and shows no distinct hot thread (<0.05%).
The `cerastream-core::switching::{graph,audio_graph}` per-buffer metric/clock probes are
part of a separate switching subsystem that is **not referenced by the engine bin** (grep:
no `switching::graph` use in `crates/cerastream/src`) — they do not run in the program path.
**Not-hot; no fix.**

## Summary

| # | candidate | verdict | fix |
|---|-----------|---------|-----|
| 1 | preview appsink `to_vec()` | not CPU-hot, wasteful per-frame alloc (no-watcher) | **subscriber-gated skip** (−644 KB/s alloc, 0 board regression) |
| 2 | `Fmp4Segmenter` mutex callback | not-hot (cold: idle-preview only) | none |
| 3 | spool mutex + sync IO | not-hot (cold in steady state) | none |
| 4 | engine-wide lock fan-in | not-hot (0.20% supervision total) | none |
| 5 | 2 ms poll loop | not-hot (cold: manual switch, ≤500 ms) | none |
| 6 | pad-probe metric locks | not-hot (<0.05%) | none |

The refactored engine has no lock/copy/poll CPU bottleneck at the measured bitrates on
RK3588; the one measured inefficiency (a per-frame preview allocation on the no-watcher
path) is fixed behaviour-preservingly.
