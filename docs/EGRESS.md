## RIST relay address

Supply a DNS hostname, IPv4 address or IPv6 address. The RIST transport
adds brackets around IPv6 if needed. Supply the port separately. SRT
continues to use its own address resolver.

## RAM catch-up window

The RAM ring keeps 2 to 8 seconds of media, based on the configured SRT
latency. Its byte budget includes 25% headroom and is capped at 64 MiB.
Raising the maximum bitrate with `set-bitrate` or `reload-config` grows the
ring if needed, even during standby. Lowering the maximum keeps the larger
allocation until the session ends. The reconnect margin still covers retained
media sent at a higher ceiling until it leaves the replay window.

A passthrough camera ignores the maximum bitrate. Its ring keeps the same 2 to 8
seconds of whatever the camera sends, up to the 64 MiB cap, and allocates memory
as media fills it.

When a lost connection is replaced, the ring sends what is still inside its window and
drops only what is older. It sends at 1.25 times normal speed while the link has room,
so a full 2 second window has caught up with live after 7 seconds or more. See
[ADR-0009 section 6](adr/ADR-0009-transport-survivability.md#6-the-ram-catch-up-ring).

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
instead discards the entire queue before live output resumes.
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
