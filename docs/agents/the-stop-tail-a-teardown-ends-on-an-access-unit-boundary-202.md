<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## THE STOP TAIL: A TEARDOWN ENDS ON AN ACCESS-UNIT BOUNDARY (2026-09-19) [EXISTS — Rock 5B+ A/B]

A stopped stream ended mid-access-unit, so the final access unit of the recording
was damaged: `ffmpeg -xerror` exits **183** (`AVERROR_INVALIDDATA`) with
`corrupt input packet`, the H.264 decoder reports
`error while decoding MB <x> <y>`, and an AAC tail reports
`Input buffer exhausted before END element found`. Three sites in
`Session::teardown` discarded already-encoded bytes at whatever offset the unwind
landed on, and each now has a BOUNDED drain in front of it
(`engine/teardown.rs`):

| # | Discard site | Drain | Ceiling |
|---|---|---|---|
| 1 | `set_state(Null)` sent **no EOS**, so `mpegtsmux` never flushed its final packet | push EOS into the graph, wait for the program appsink to report EOS | `DRAIN_EOS_MS` = 600 |
| 2 | `ring.close()` made the egress worker leave `next_unsent` at once, abandoning the queue | wait for the ring backlog to reach 0 | `DRAIN_RING_MS` = 150 |
| 3 | `transport.stop()` closed the socket under libsrt's LIVE-mode `SRTO_LINGER = {0,0}` | poll `SRTO_SNDDATA` to 0 and allow negotiated receiver playout within the same budget | `DRAIN_SEND_BUFFER_MS` = 300 |

A peer can acknowledge packets before its timestamp-based delivery queue
releases them to the listener. Stage 3 allows the negotiated send-side
playout delay and ACK drain concurrently. A longer holdback still hits the
same 300 ms ceiling. Neither observation proves the last byte was read.

When replacing a layout, end the picture at the compositor output and
sound at the program outputs. A missing camera cannot be relied on to
forward EOS. The same stage 1 timeout still applies.

A live change that goes on with the same connection skips stage 3: nothing is closed, so
nothing is discarded. See
[the connection during a live change](../notes/session-retirement.md#the-connection-during-a-live-change).

The drains aim for an access-unit boundary while sends are allowed. A client
Stop can drain the tail. An operator Stop closes normal admission immediately.
An admitted piece may finish. On a settled, healthy SRT or SRTLA graph without
a disk spool, `engine/egress/picture_tail.rs` may finish only the video unit
already started on that socket [EXISTS, host tests only]. The local mux takes
one access unit per video buffer. Follow its video PES start, PID and packet
counters through the declared length or, for a zero length, up to but never
including the next start. Filter out other tracks even within one group.
Never count a marker, failed send or replay as a picture start.

The 100 ms admission window runs from operator acceptance, not from EOS.
No retry, new socket or new drain stage. An admitted call retains the 250 ms
socket timeout. Quarantine revokes the exception. See the [IPC contract](../adr/schema.md).

- **The configured tail waits share the teardown budget with the egress join.**
  `the_configured_tail_waits_and_egress_join_fit_the_teardown_budget` verifies
  the three drain ceilings plus the join fit the 5 000 ms teardown budget.
  This is not an end-to-end deadline; see the
  [Stop and shutdown limits](../notes/session-retirement.md#known-stop-and-shutdown-limits).
- **`SRTO_LINGER` is deliberately NOT set, and setting it is the obvious wrong
  fix.** `l_linger` is an integer **seconds** field
  (`srtcore/core.cpp::closeInternal` → `seconds_from(...)`), so its smallest
  non-zero value is an order of magnitude past this budget; it applies to EVERY
  `srt_close` including the reconnect path, where discarding the buffer is
  CORRECT (the ring replays it) and a stall is actively harmful; and it waits on
  exactly the `m_pSndBuffer->getCurrBufSize()` counter `SRTO_SNDDATA` reports, so
  the explicit poll costs nothing new and buys millisecond granularity plus a
  deadline this module owns. There is no GStreamer element property in play
  either — egress is `appsink → libsrt FFI`, never an `srtsink`.
- **The appsink is asked, never the bus.** `bus_loop` is the only party allowed
  to pop the session bus (the audio-level tap rides the same drain), so a second
  reader would race it for the EOS message. `gst_app_sink_is_eos` also answers
  the stronger question: it is true only once no further sample can be pulled.
  `Session::program_sink` exists for this and nothing else.
- **The EOS flush is the whole cost, and the cost IS the recovered media.**
  Measured on a Rock 5B+ across 1080p30/60 and 2160p30/60 × H.264/H.265, the
  stage runs **136–304 ms** while the ring and send-buffer stages cost 0 ms on a
  loopback rig. That time is the hardware encoder handing back frames it was
  holding: mean delivered duration per stop rose **+82 ms** (H.264) and
  **+107 ms** (H.265). The ceiling is ~2x the worst observed case — an earlier
  iteration shipped 250 ms and the profile retired it, because sizing this at the
  TYPICAL cost re-truncates exactly the configurations slowest to drain.
- **Worker exit ends the wait, not necessarily the backlog.** With a live
  worker, wait for pending reconnect results even when the ring looks empty.
  Otherwise a down link or spent reconnect window ends the wait immediately.
- **Stop on an SRT input ends the program behind the input switches.** [EXISTS;
  host-verified, not yet run on a board] Both switches hold SRT pictures and sound for
  the input's latency, which is longer than the 600 ms ceiling, and a blocked idle
  input can hold its own source for almost as long. An EOS at the sources therefore ran
  out of time, and two blocked idle inputs could pass the 1,500 ms native cutoff and
  quarantine the stream. `drain_program_eos` sends it to the picture and to every
  audio track right behind their switch or mixer instead. What still waits is dropped,
  and NULL stops the sources. The switch must not hear that the program has ended:
  it would tell the queues in front of it, and `queue` then drops a query without
  answering it. A decoder that asked would wait for good, and hold up its close and
  NULL. Events are therefore dropped like data: GStreamer sends a refused one again
  ahead of the next buffer, before any buffer probe. A live layout replacement
  also cuts at the program outputs, even for a healthy rate change. Waiting
  upstream pictures and audio can be lost. Work already downstream still drains.
  Other live changes keep EOS at the sources.
- **Video and audio failures are alternatives of ONE defect.** The cut lands in
  whichever elementary stream owned the final partial packet, so a run shows
  either a video `corrupt input packet` or an AAC `Input buffer exhausted`, never
  reliably both — which is also why the defect reads as intermittent.

Teardown logs one summary when it reaches the end of the drain stages.
An early return, for example if native EOS work cannot start, skips this line:

```
teardown: stop tail  eos=complete/165ms  ring=complete/0ms  sndbuf=complete/0ms
```

`ring=worker exited with backlog` reports unsent chunks, not a Stop cause
or a byte count. `ring=complete` means no unsent chunks remain in RAM.
Sent chunks may still be retained for replay, and eviction, skipping to
live or handing data to disk can also clear the backlog. Neither the ring
nor the socket depth proves what a viewer saw or a recorder saved.

**Board A/B (2026-09-19, Rock 5B+, kernel `7.2.0-ceralive-rk3588`, slot B).**
Before (`origin/main` `c80e0cc`, same cross toolchain): **11 of 24** sessions
ended mid-AU — H.264 3/12, H.265 8/12. After: **0 of 20**, both codecs, zero
`corrupt input packet` / `error while decoding MB` /
`Input buffer exhausted`. The `change-config` resolution transaction, which runs
this unwind plus a rebuild, moved from a 770 ms worst case to **939 ms** — 47 %
of the 1.991 s live-disable/source-switch reference, so the fast-switch class is
not regressed. Evidence, harness and its two corrected receiver-side confounds:
`.omo/evidence/stop-tail-20260919/REPORT.md`.

**Two limits, stated rather than implied.** The kill-mid-composition scenario was
NOT reproduced — that board's HDMI-RX reads `Link has been severed` and no camera
is attached, so there is no second video device to compose; the resolution-change
transaction is the closest available proxy. And the rig is loopback, so the
send-buffer drain measured 0 ms throughout: its 300 ms ceiling is sized for a
real network's ACK round trip and is UNEXERCISED by this evidence.

