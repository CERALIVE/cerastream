## RIST relay address

Supply a DNS hostname, IPv4 address or IPv6 address. The RIST transport
adds brackets around IPv6 if needed. Supply the port separately. SRT
continues to use its own address resolver.

## Program clock

[EXISTS, host only] The program clock (PCR) is on the picture's track from
the first packet of every graph, for H.264 and H.265, encoded or passed
through, with any sound. A receiver can take another clock track for
another program, so it never moves.

The stock mux gives the clock to the first track whose caps it knows. It
writes no tables or clock until that track has data. Sound is often ready
first. `engine/program_clock.rs` therefore does two things:

- Right before the graph plays, it stores the picture's codec on the mux
  pad. The graph has already fixed that codec and the pad accepts no other.
  The mux then takes the picture's track for its clock. The picture's own
  caps replace the stored ones.
- Until the first picture, it writes PAT, PMT and a clock without payload
  before early sound, at the mux's own intervals. The clock comes from the
  timestamp the mux gave that sound. Sound is neither held back nor changed.
  Null packets fill the group to seven.

The first picture can be older than the sound already sent. Its clock would
step back, so the engine clears that one field until the mux's clock is
ahead. On a retained connection the last accepted clock sets the same limit.
The new graph sends its tables and first advancing clock before early sound,
even one tick after that limit. The 40 ms interval applies only to repeats.
The mux's next tables go on counting from the ones the engine wrote.
With sound moved earlier by its offset, the clock can step forward by about
that offset at the first picture.

## Retained connection

[EXISTS, host only] A live change can replace the MPEG-TS mux while the
receiver keeps reading the same connection. `engine/kept_link.rs` hands
over the last complete packet accepted by the transport for each PID,
after the old worker joins. This is not an acknowledgement from the player.
A fresh connection does not inherit this history.

`engine/mux_continuity.rs` gives each continuing PID one fixed counter
offset on its first packet from the new mux. Payload advances by one,
wrapping from 15 to 0. Adaptation-only packets hold the previous value.
New PIDs and null packets keep their counters. Only the low four counter
bits change in each packet, before the program tap and RAM ring. Media
order stays intact. Retries and disk replay use the adjusted bytes directly.

`engine/mux_timeline.rs` keeps the first playing base on the shared clock.
Each replacement adds the elapsed base difference to audio and video TIME
segments at the mux, including late audio. The mux writes PTS, DTS and PCR
on that timeline. A failed trial and its rollback follow the same rule.
Each mapped segment also restores the original base time on the mux alone.
Otherwise a missing track makes its next wake wait for the age of the
stream a second time. A manual microphone switch selects its intended
pad again after the PAUSED reset, before any source can start.
Source timing, audio delay and preview stay local. After the first picture,
nothing fills a capture gap or guarantees regular PCR spacing. A new Start or incompatible graph
gets a fresh epoch. Reconnecting a running graph replays its original bytes;
it does not restart that graph's clock.

Later jumps remain jumps. A pending gap or unsent tail at retirement
passes to the next ring for normal discontinuity marking, even if a whole
cycle of counters was lost. A short send counts a split packet only once
its remaining bytes are accepted. A separate replay marker is not media.
For disk replay, count unread records and any unsent retry suffix, not
allocated bytes. A fully consumed active file still uses disk space but
does not signal loss on a retained connection.

## RAM catch-up window

The RAM ring keeps 2 to 8 seconds of media, based on the configured SRT
latency. Its byte budget includes 25% headroom and is capped at 64 MiB.
Raising the maximum bitrate with `set-bitrate` or `reload-config` grows the
ring if needed, even during standby. Lowering the maximum keeps the larger
allocation until the session ends. The reconnect margin still covers retained
media sent at a higher ceiling until it leaves the replay window.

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

Use a dedicated directory owned by the engine account under a trusted parent.
The engine sets it to `0700` on every open and creates segments with `0600`.
It refuses a symlink or a directory owned by another user.

The effective ring budget is `min(max_bytes, free(/data) − data_reserve_bytes)`.
The appsink pushes encoded chunks into the bounded RAM ring. The egress worker
owns sends, reconnects and segment I/O. It offers one effective transport
payload at a time on both live sends and replay. A failed or short send
leaves the unaccepted suffix in RAM or starts the configured disk queue
with that suffix. Overflow evicts the oldest segment. At zero budget the
spool drops incoming chunks but can still drain.

A refused write leaves one gap at the tail, after older queued media and
retries. Consecutive refusals share that gap. The next stored record carries
it in the segment index. If the queue drains first, the live ring takes
over the announcement. A retained handover also carries a pending gap
when no record was stored. A failed marker offer does not count as delivery.
An interrupted append cannot move the next record past the last committed
byte. A refused RAM push also marks the next accepted chunk, not an older
one still waiting to be sent.

Trimming an accepted prefix does not move the RAM rewind floor. A replacement
connection can still replay earlier retained records, then the marked suffix.
Records already handed to disk stay outside the RAM replay window.

**Early detection.** An `SRTO_SNDDATA` depth of at least 200 packets and ten
unchanged RTT samples 20 ms apart can trigger a link-down alarm. Falling
depth or increasing peer feedback resets the stale run.

- **No disk spool (default):** keep sending on the original socket. Accepted
  media counts for liveness but cannot clear `down` or announce a resume
  until the peer's ACK + NAK count rises. Continue without rewind. Every
  SRT socket waits at most 250 ms per send on a full buffer (`SRTO_SNDTIMEO`).
  Retry the same bytes so libsrt can drop late packets and make room.
  Stop retrying on acceptance, a real error, Stop or retirement. Only a real
  error triggers reconnect.
- **Disk spool configured:** pause sends and recheck once after 1000 ms.
  Keep the socket if the queue shrank, otherwise replace it. There is no
  send timeout. While down and not terminal, an unsent backlog older than
  the RAM window also engages the spool. Congestion alone does not.

**Replay.** After recovery, `drain_spool` calls `drain_step` in 50 ms slices,
moving new RAM data to the disk tail between slices. The worker checks time
between records, not during a blocking send. There is no chunk quota.
`drain_tick` is test-only. The spool disengages under lock when caught up.
On a failed or short write, the worker retains one unsent record suffix in
memory and retries it before reading the next record. A disk read error
instead discards the entire queue and marks the first subsequent live
payload, even if a new graph takes the connection before that payload.
The marker at the start of replay cannot announce this later loss.
Once replay starts, eviction of unread records marks the first surviving
disk record, even if the worker yields after a retry or an ordinary send.
Retiring a fully consumed segment does not introduce a gap.

**Lossless discontinuity marking.** At a RAM rewind, gap or disk replay head,
the worker sets bit 7 of an existing adaptation flags byte. If the first
packet is payload-only or its adaptation field has length zero, the worker
first sends a separate 188-byte adaptation-only packet for the same PID.
It has AFC `0x20`, adaptation length 183, flags `0x80` and 182 stuffing
bytes (`0xff`). The original packet follows unchanged. A retry starting
inside a packet is never interpreted as a TS header.

Only payload advances a PID's four-bit continuity counter. The marker
establishes `(first_payload_cc - 1) mod 16`, so a payload at 0 follows a
marker at 15. Other PIDs and subsequent packets keep their original counters.
The marker is its own write, never appended to a full 1,316-byte SRT or RIST
payload. Reduced SRT and FEC limits still apply. A failed marker leaves the
entire media record pending. Marker bytes never advance the media cursor,
consume spool space or record liveness. The disk index remembers gaps by
record offset so a gap inside the queue survives until replay.
This marks a continuity boundary, not a program clock reset. The worker
does not identify PCR PIDs or restamp PCR, PTS or DTS.

**Watchdog.** Only positive transport acceptance, including during replay,
records egress liveness. It does not prove receiver delivery. RAM retention,
disk writes, drops and handshakes do not count. After startup, supervision
requires fresh production and either recent acceptance or a bounded reconnect
allowance. Terminal reconnect withholds the ping.

**Why age matters (2026-09-20).** On an
Orange Pi 5+ with a real HDMI-RX source at 4500 kbps, the detector fired 0.361 s
after an all-links-down cut, the configured spool absorbed **0 bytes** for the whole
200 s cell, and the catch-up ring discarded the backlog nine times instead — with
117 MB of effective spool budget available. The same
cell at 300 kbps is the control — there `send()` fails first, and the spool absorbed
3.73 MB with zero skips. See the [historical drill](agents/the-spool-engages-when-the-ring-ages-out-not-only-on-a-send.md)
and ADR-0009 §6.5.1.
