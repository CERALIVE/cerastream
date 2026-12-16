## Egress spool ring (Task 29)

A disk-backed bounded **spool ring** sits beside the `appsink → transport` path
(`crates/cerastream/src/spool/`). It is **app-side** — plain file I/O, **not** a
GStreamer buffer element — so it can never block upstream capture/encode, and the
egress topology stays `mpegtsmux → appsink → libsrt FFI` unchanged. It is **off by
default**; with the flag off the live path is byte-identical to a build without it.

Configure it under `[spool]` (defaults shown):

```toml
[spool]
enabled = false              # OFF by default — zero impact on the live path
max_bytes = 1073741824       # 1 GiB ring budget
data_reserve_bytes = 536870912  # 512 MiB /data floor the ring never crosses
dir = "/data/ceralive/spool"
```

The effective ring budget is `min(max_bytes, free(/data) − data_reserve_bytes)`.
While **online** the ring is bypassed and stays empty; when **all links are down**
(Task 31: the appsink's `transport.send` fails) the ring engages and encoded
MPEG-TS chunks are written to fixed-size segment files on the durable `/data`
partition instead of being dropped — the appsink callback returns `Ok` so the
pipeline stays alive, and it keeps recording frame-liveness ticks so the watchdog
reads "alive, just buffering" (only a true frame stall withholds the ping). On
reconnect the supervision loop drains the ring back to the transport FIFO in
**bounded batches** (`drain_tick`, so the run loop and watchdog stay responsive
during a large flush); the ring stays engaged until the backlog catches up, then
disengages atomically and live pass-through resumes. The first drained MPEG-TS
packet has its adaptation-field `discontinuity_indicator` bit rewritten in place
(Task 30) so the downstream demuxer resets across the store-and-forward gap; every
later replayed packet and the live path stay byte-identical. Overflow drops the
**oldest** segment (drop-oldest ring overwrite, never blocks the producer); if free
`/data` falls below the reserve the ring stops accepting writes (drop incoming) but
keeps draining, so it provably cannot fill the partition (1 GiB + 512 MiB against
the 2048 MiB `/data` floor — see `image-building-pipeline/docs/partition-contract.md`).

**A send failure is not the only way the ring engages (2026-09-20).** ADR-0009
§3.5's early detector declares the egress down from the `SRTO_SNDDATA` depth alone
and blocks the worker, so at a real camera bitrate no `transport.send` is ever
attempted during the outage and the send-failure engage site is unreachable. On an
Orange Pi 5+ with a real HDMI-RX source at 4500 kbps, the detector fired 0.361 s
after an all-links-down cut, the configured spool absorbed **0 bytes** for the whole
200 s cell, and the catch-up ring discarded the backlog nine times instead — with
117 MB of effective spool budget available. The ring's own age check is therefore an
engage edge too: with a disk tier configured, "the window ran out" moves the backlog
down a tier rather than throwing it away. Nothing changes without a spool, nothing
runs until a backlog has actually aged past the window, and absorbed bytes still
record no liveness, so the anti-zombie watchdog backstop is unaffected. The same
cell at 300 kbps is the control — there `send()` fails first, and the spool absorbed
3.73 MB with zero skips. See `AGENTS.md §THE SPOOL ENGAGES WHEN THE RING AGES OUT`
and ADR-0009 §6.5.1.
