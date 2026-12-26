# Keep the SRT session through a short link outage

Status: [EXISTS] Session retention tested on a workstation and a
[ROCK 5B+](#board-results-2026-12-24). Recovery keyframes tested with x264
on a workstation and with Rockchip H.264 and H.265 on a
[ROCK 5B+](#recovery-keyframes-on-the-rock-5b-2026-12-24).

## Recovery policy (2026-12-23)

At 200 or more queued packets and ten 20 ms samples with unchanged RTT,
the worker can report the link down. The alarm used to pause sends and
check the socket once after 1000 ms. If the backlog had not shrunk, the
worker replaced the socket. That closed a usable session during a 2 s cut.
Only sessions with a disk spool still do this. They have no send timeout.

Without a disk spool (the default), the worker keeps sending on the same
socket. Accepted media still records egress liveness. It does not clear
`down` or announce a resume while the peer is in doubt. A rise in the
peer's cumulative ACK + NAK count clears `down`. The next accepted media
send announces the resume without rewinding.

Only SRT and SRTLA sessions with a program encoder, no disk spool and
no RTMP input qualify. When an answer ends doubt, egress signals the session's bitrate thread
to [request a program keyframe](keyframe-routing.md) only if at least half
the SRT latency in force (the receiver's maximum if lower) elapsed since
the previous observed increase in ACK + NAK on this socket. At 2 s latency that means 1 s of silence.
The alarm can come late, so its timestamp does not start the clock.
Missing or decreasing counts and socket replacement reset this history.
Shorter gaps or an unknown previous answer still resume normally.

A new alarm, failed or partial send, or reconnect invalidates an unclaimed
request. A replacement socket earns its own request on the first complete
RAM ring send without a silence threshold, since media was already lost.
Spooled sessions never request one, even after replay. The request cannot repair
already encoded backlog.

The bitrate thread claims the request, then checks Stop, closed sends,
link state and cancellation before taking the bounds writer lock. It drops
repeats within one configured GOP (frames divided by program fps, using
the two-second program default if unavailable). Passthrough has no such
thread. Retirement cancels admission before the Stop tail drains. An
already admitted event can finish. Refusal or loss of the keyframe leaves
the next periodic keyframe as the fallback, without a retry burst.

Every SRT socket in this mode sets `SRTO_SNDTIMEO` to 250 ms per send
on a full buffer. A timeout accepts no bytes. The worker offers the same
bytes again until acceptance, a real error, Stop or retirement. Each
offer runs libsrt's late-packet drop to make room, so a smaller queue
alone cannot prove the peer answered.

A real send failure starts the existing reconnect path. There is no engine
timer for replacing a silent socket. libsrt ends the session once its idle
limit (5 s by default) has passed and it has made more than 16 expiry checks.
If only the uplink fails, the sender can still hear the receiver's keepalives.
The receiver's own idle limit then decides when it closes the session.
A longer limit or a lost goodbye can extend the wait. Five seconds is not
a recovery guarantee.

**High fixed bitrates.** The 250 ms limit bounds one send, not recovery.
If a cut fills the send buffer, recovery can be slow after both two-way
and uplink-only cuts. The buffer can fill at about 43 Mbit/s with 2 s
latency or 17 Mbit/s with 5 s latency, roughly half those rates with
reduced packet sizes. If a gap exceeds a plain SRT receiver's 8192-packet
buffer, the receiver ends the session for that gap only when the buffer
is empty and both timestamp-based delivery and late-packet drop are on.
Otherwise it rejects the incoming packet without closing the session.
With 1316-byte payloads, a 4 s cut above about 22 Mbit/s can exceed that
buffer. `irl-srt-server` has a much larger receive buffer.

## Recovery keyframes on the workstation (2026-12-24)

We compared `f9d38f9d` (session retention alone) with the original
immediate request before adding the silence threshold. Six interleaved
runs per version and path varied the cut phase across the two-second
keyframe interval. Each cut blocked both
directions for two seconds. Capacity after reopening is a percentage of
the original 8 Mbit/s. The rig added 20 ms each way and queued up to
250 ms. SRT latency was 2 s.

The engine encoded a moving noise patch in SMPTE bars at 720p30 with
x264, adaptive 500 to 6000 kbit/s. The fixture disabled scene cuts on both
versions to keep a 60-frame interval. Every run reached the 6000 target
without an alarm before the cut. We matched each decoded viewer picture
to the same run's undamaged encode by timestamp and compared all pixels.

Milliseconds from the first picture back after a gap to a picture that
stayed clean through the end of observation, 40 s after reopening.
The initial stall is not part of this time. Each cell is median / worst.

| Receiver and return capacity | Session retention alone | With recovery keyframe |
| --- | ---: | ---: |
| `irl-srt-server` 100% | 949 / 1767 | 85 / 100 |
| `irl-srt-server` 40% | 934 / 1802 | 66.5 / 104 |
| `irl-srt-server` 25% | 2839 / 4140 | 2508 / 2635 |
| `irl-srt-server` 15% | 2867.5 / 3766 | 4033.5 / 4081 |
| Plain SRT 15% | 4681 / 5206 | 3693 / 5674 |

Each run in this table had one alarm and no replacement. On the server at 100%
and 40%, all six pairs at each capacity cleared sooner, but the longest
viewer gap still took about two seconds. At 15% (1.2 Mbit/s), damage
lasted longer in four of six server pairs. The first matching picture
arrived after a median 50 ms with the request, but damage returned.
Sustained recovery took a median 1166 ms longer. On plain SRT the
request helped five of six pairs but the worst run got 468 ms longer.
These are host observations, not a safe capacity threshold or a
prediction for hardware encoders.

In the earlier three uplink-only pairs there was no median gain: 933 ms
with or without the request. The request came 0.94 to 1.07 s after the
uplink reopened. In two runs a periodic keyframe had already gone out.
The workstation keyframe was about 1.6 times an ordinary picture. In
the earlier ROCK 5B+ recordings after a cut, periodic keyframes were
10 to 27 times an ordinary picture. The workstation can understate the
burst. The [ROCK 5B+ test](#recovery-keyframes-on-the-rock-5b-2026-12-24)
measured the requested pictures with Rockchip H.264 and H.265.

### Half-latency rule

Across the earlier 90 damaged two-second cuts, the combined stats traces
showed 2007 to 2080 ms between ACK or NAK advances around reopening.
All would meet the 1000 ms threshold. This is a trace check, not a rerun.

We then compared `f9d38f9d` with the half-latency rule on the same x264
rig, three runs per version and path. All paths used `irl-srt-server`.
The last two rows had no cut, only 60 seconds of independent 0.5% packet
loss on the uplink. Counts are actual requests at the encoder. Main
requested none in any run.

| Path | Requests with the rule, per run | Median damage after return, main to new |
| --- | --- | --- |
| Direct, 2 s cut | 1, 1, 1 | 933 to 100 ms |
| Only SRTLA link, 2 s cut | 1, 1, 1 | 899 to 133 ms |
| One of two SRTLA links cut for 2 s | 0, 0, 0 | No damage on either version |
| Direct, loss only | 0, 3, 1 | No single return |
| Only SRTLA link, loss only | 1, 1, 1 | No single return |

With one path still working the peer went quiet for 398 to 433 ms.
The original rule requested a picture in all three earlier runs even
though none was damaged. The new rule suppressed all three.

Loss alone can still trigger a request. Of 66 alarms on the changed
engine without a cut, seven had 1000 to 1400 ms of silence and triggered
a request. The other 59 did not. Both versions showed some damaged
pictures under sustained loss. Silence measures missing feedback, not
whether a path was cut or a viewer needs a new reference picture.

We also measured a rule that skips the request when the answer reports
only a few lost packets that can still be replaced in time. After single
lost packets it made no measurable difference: the replacement took 2 s
or longer in 2 of 16 cases with the rule and in 2 of 26 without it. With
a packet lost just before a 1.25 s cut, the rule suppressed the needed
request in all three runs, and the picture was clean 0.84 s later on
average than without it. So the rule was left out.

## Recovery keyframes on the ROCK 5B+ (2026-12-24)

The board encoded HDMI 1080p59.94 with its Rockchip H.264 and H.265
encoders, adaptive 500 to 6000 kbit/s, with 2 s latency. The scene was
bright, detailed and still, at about 4.1 Mbit/s before the cut. We
compared `b88cba2c` with the same commit plus this change.

A workstation on Ethernet ran `irl-srt-server` and the viewer. It made
the cuts at a relay with 8 Mbit/s and 20 ms delay each way. For SRTLA,
`srtla_send` ran on the workstation too.

Each run had one 2 s cut in both directions and 40 s of watching. The
three values in a cell are three cut moments within the keyframe
interval, always in the same order. Damage counts from the first data
back at the viewer until the picture stays clean. Bitrate counts from the
start of the cut until the target is back at 5400 kbit/s. All values are
seconds.

| Path and codec | Damage, before | Damage, new code | Bitrate back, before | Bitrate back, new code |
| --- | --- | --- | --- | --- |
| Only SRTLA link, H.264 | 1.70, 1.02, 0.38 | 0.15, 0.07, 0.07 | 28.0, 26.5, 29.8 | 30.1, 27.4, 30.8 |
| Only SRTLA link, H.265 | 1.72, 1.04, 0.35 | 0.14, 0.12, 0.10 | 25.1, 27.5, 31.9 | 30.2, 29.6, 29.9 |
| Direct SRT, H.264 | 1.70, 1.00, 0.35 | 0.07, 0.09, 0.10 | 23.1, 26.5, 25.8 | 26.1, 25.4, 26.9 |
| Direct SRT, H.265 | 1.70, 1.02, 0.37 | 0.07, 0.03, 0.09 | 24.0, 23.5, 24.7 | 24.1, 24.5, 25.8 |

The new code asked for exactly one picture in every run. The old code
asked for none. Both had one alarm per run, never replaced the stream and
stalled for 2.02 to 2.20 s. The requested picture was 59 to 167 KB. It
was always smaller than the median keyframe before the cut, which was
125 to 181 KB.

Two earlier attempts that day stopped during runs of the old code and are
not counted. In one the scene was too plain. In the other the recorder on
the workstation lost packets.

**Busy moving scene (2026-12-25)**

The scene above was still, so we repeated the direct SRT cuts with a busy
one. A USB camera sent 1080p30 as MJPG. It filmed a screen that played a
lively full-screen video with a hard scene change every 2.6 to 5.4 s. The
engine builds, the link and the way of counting were the same. The two
values in a cell are two cut moments within the keyframe interval, in
seconds.

| Direct SRT | Damage, before | Damage, new code | Bitrate back, before | Bitrate back, new code |
| --- | --- | --- | --- | --- |
| H.264 | 1.70, 1.00 | 0.07, 0.07 | 27.1, 26.5 | 28.1, 26.5 |
| H.265 | 1.74, 1.01 | 0.07, 0.10 | 27.1, 28.5 | 28.1, 26.5 |

Each of the four counted cuts with the new code brought exactly one
requested picture. The viewer had a clean picture 0.07 to 0.10 s after
data came back, instead of 1.0 to 1.7 s. Every run had one alarm and
stalled for 1.97 to 2.04 s.

The requested picture was 36 to 40 KB, 0.53 to 0.63 of the median keyframe
before the cut. It is small because the bitrate target is only 2.4 to
2.7 Mbit/s when the link returns. So it is slightly coarser than the
keyframes before the cut.

The bitrate came back between 2.1 s sooner and 1.0 s later. Two cuts per
codec cannot rule out a rare fault or show a small difference in alarms
or bitrate.

One H.265 run of the new code was repeated because the view of the camera
was blocked for 6 s. The load on the workstation was above our own limit
of 30 during some runs. No packet was lost and no picture was damaged
outside the cuts.

**What it costs**

- The bitrate comes back about 1 s later. With the still scene the median
  of six pairs was 1.07 s with H.264 and 1.03 s with H.265. Single pairs
  ranged from 2.0 s sooner to 5.1 s later.
- Packet loss without a cut can trigger requests too. With 0.5% loss for
  three minutes there were 4 requests with H.264 and none with H.265.
  The H.264 picture was damaged for about 49 s in total and the bitrate
  target averaged 1.0 Mbit/s. With H.265 it was about 1 s and 5.5 Mbit/s.
  The old code did not run this test on the board. On a workstation its
  bitrate fell the same way in all six runs. On the board, most of the
  damage came after the last request. A small part in the first 35 s
  cannot be ruled out.
- A cut of only the uplink showed no gain. This was measured on the
  workstation, not on the board.
- If only about 15% of the capacity returns, the picture can stay damaged
  longer than before. This too was measured only on the workstation.

**What was not shown on the board**

- This change on the current main. Both sessions ran it on `b88cba2c`.
- A moving scene over SRTLA, with packet loss, or at 60 pictures per second.
- The old code under packet loss without a cut. Only the new code ran it.
- Manual keyframe requests. None were sent during the sessions.
- Stop during a cut. It was not run for this change. The three clean
  stops [below](#board-results-2026-12-24) are from the earlier session
  retention test.
- Modems and mobile networks.
- SRTLA running on the board itself.
- Two physical links.
- Audio.

## Workstation results

**Finished code (2026-12-23).** Workstation tests used real SRT and SRTLA,
the egress worker and bitrate controller, and no disk spool. The viewer
counted numbered 1316-byte MPEG-TS chunks at UDP output, not decoded frames.
Each direction had 20 ms delay and a 250 ms queue. Across 33 matched cases,
successful socket replacements fell from 29 to 3. Failed attempts do not count.

**Adaptive bitrate.** At 6 Mbit/s with 8 Mbit/s per link and 2 s SRT latency,
the longest viewer gaps changed as follows. Cuts blocked both directions.
All SRTLA cases used `irl-srt-server`.

| Path and cut | Before | Finished code |
| --- | ---: | ---: |
| SRTLA, only link, 2 s | 8.787 s | 2.028 s |
| SRTLA, only link, 4 s | 6.401 s | 4.037 s |
| SRTLA, one of two links, 2 s (three runs) | 3.127 to 3.134 s | 6 ms each |
| Direct SRT, plain receiver, 2 s | 6.496 s | 0.367 s |
| Direct SRT, `irl-srt-server`, 2 s | 8.482 s | 2.032 s |
| Direct SRT, plain receiver restarted during the 2 s cut | 3.197 s | 7.240 s |
| Direct SRT, `irl-srt-server` restarted during the 2 s cut (matched repeat) | 10.352 s | 7.444 s |

The longest gap is not the whole cost. In the plain receiver's 2 s cut the
viewer still stalled for 1.7 s in total and lost 2.0 s of media.

Without a receiver restart, keeping the only link's session came with a slower
bitrate climb. The target fell to 500 kbit/s instead of 3400 kbit/s.
Measured from the start of the 2 s cut, it reached 5.4 Mbit/s again in
27.5 s instead of 12.2 s on the plain receiver and 26.6 s instead of
14.3 s on `irl-srt-server`. SRTLA over its only link was slowest: 31.2 and
35.6 s in two runs, instead of 14.8 s. With one of two links cut it was
faster: 5.0 to 5.7 s instead of 6.8 to 9.5 s.

**Fixed bitrate.** These direct SRT runs used 5 s latency, a link at twice
the stream rate and a plain receiver with its buffer enlarged to 32 MiB.
Short gaps still added up to long stalls. Total stall time sums all gaps
over 100 ms. Missing media counts the production time of absent chunks.

| Rate and cut | Longest gap, before to finished | Total stall time, before to finished | Missing media, before to finished |
| --- | ---: | ---: | ---: |
| 20 Mbit/s, 4 s both ways | 6.363 to 0.305 s | 6.488 to 5.925 s | 5.244 to 2.417 s |
| 30 Mbit/s, 4 s both ways | 6.343 to 0.973 s | 6.468 to 5.342 s | 5.219 to 1.299 s |
| 20 Mbit/s, 8 s uplink only | 8.128 to 8.255 s | 9.477 to 8.255 s | 5.264 to 8.258 s |

During the 8 s uplink-only cut, the viewer lost about 3 s more media
despite spending less time stalled. Both versions replaced the socket once.

## Board results (2026-12-24)

The ROCK 5B+ encoded HDMI 1080p59.94 in hardware H.264 with an adaptive
target of 500 to 6000 kbit/s and 2 s latency. An Ethernet-connected
workstation ran `irl-srt-server` and made the cuts at a relay with 20 ms
delay each way and 8 Mbit/s per path. Both `srtla_send` 4.3.1 and
`srtla_rec` ran on the workstation, not the board. No modems or mobile
network were involved. The board ran test builds of its Rockchip and
libuvc GStreamer plugins, the same for both versions. The scene was nearly still, so every completed
run also had to pass a live-picture check. All passed.

Longest viewer gap in seconds per run, comparing `78cc04e6` with `c62be580`:

| Case | Before | New code |
| --- | --- | --- |
| Only SRTLA link, 2 s cut | 8.96, 8.98, 8.98 | 2.05, 2.08, 2.04 |
| One of two SRTLA links, 2 s cut | 10.48, 3.16, 3.17 | No stall (0.03, 0.02, 0.05) |
| Direct SRT, 2 s cut | 8.61, 8.65, 8.59 | 1.97, 2.04, 2.04 |
| Only SRTLA link, 12 s cut | 13.76, 13.74 | 14.32, 14.35 |
| Direct SRT, 12 s cut | 13.66 | 12.29 |
| 10 minutes without a cut | No stall | No stall |
| Stop 1 s into a cut | Not run | 3 clean stops, no new connection |

The new code kept the original publisher in all nine 2 s cuts. The old
code replaced it every time. Both reconnected on every 12 s cut.
In the third run with one of two links cut, the new code showed small
damaged spots until the next keyframe. The picture kept moving.

After a 2 s cut on the only SRTLA link, the picture returned with damaged
blocks until the next keyframe (one every 2 s). It was clean about 4 s
after the cut ended with the new code, compared with 10 s before.
This test ran before
[recovery keyframes](#recovery-keyframes-on-the-rock-5b-2026-12-24)
were added.

Seconds from cut onset until the bitrate target first returned to 5400 kbit/s:

| Cut | Before | New code |
| --- | --- | --- |
| Only SRTLA link, 2 s | 13.9 to 14.0 | 28.0 to 34.3 |
| One of two SRTLA links, 2 s | 26.1, 7.8, 8.7 | 5.9, 5.9, 13.0 |
| Direct SRT, 2 s | 13.6 to 13.7 | 25.1 to 29.2 |
| Only SRTLA link, 12 s | 18.8, 21.8 | 28.4, 41.6 |
| Direct SRT, 12 s | 18.7 | 36.5 |

The rest of this note records the earlier fixes and their measurements.

## Defect and scope

The egress worker could declare a link down from elevated `SRTO_SNDDATA`, stale
RTT and non-decreasing depth, pause sending, then unconditionally stop/start the
transport 1000 ms later. Closing the old SRT socket emits SHUTDOWN even if it has
recovered by then. The supplied host investigation recorded both endpoints
CONNECTED and sender depth zero immediately before that close, followed by the
receiver becoming BROKEN.

This change addresses the engine **amplifying a transient interruption into a fatal
disconnect**. It does **not identify what causes the initial interruption on the
Orange Pi**. That upstream trigger remains unmeasured, and **item 28 remains
blocked**. Neither bench board was contacted for this change; the supplied packet
reproduction was not rerun here.

## Deadline policy

This policy now applies only with a disk spool. `engine/egress.rs` records
the alarm depth and pauses sends during backoff. An engaged spool can
continue absorbing the ring's tail.

`engine/transport.rs::ReconnectArm::poll` shares the production reconnect schedule
and makes one decision at the existing first deadline, before `stop()`:

| Fresh deadline observation | Decision |
|---|---|
| SRT stats succeed, depth is known and `0 <= depth < alarm_depth` | Cancel the episode and retain the socket |
| Connected but depth is unchanged or growing | Stop/start as before |
| Stats fail, depth is absent or negative | Recovery unproven; stop/start as before |
| Episode came from a hard send failure, not a detector alarm | Unchanged reconnect policy |

The alarm-depth candidate is consumed at that decision, even if the subsequent
start fails. It cannot leak into a replacement socket's retry window. There is no
extra timer, busy-wait, deadline extension or unbounded deferral. Existing attempt
limits, exponential backoff and terminal/watchdog escalation remain intact.

`Recovered` is an engine-local outcome, distinct from replacement success. It
re-arms the detector and unblocks sending but does **not** rewind retained-sent
chunks into the surviving socket. Liveness and the resumed-streaming announcement
still require a successful send, not merely the recovery verdict. No start-RPC
phases, typed capture failures, IPC/binding schemas, CeraUI retry agreement or
SRT/SRTLA wire protocol changed.

### What the signal proves

The SRT adapter's `stats()` calls `srt_bstats()` before reading `SRTO_SNDDATA`.
CeraLive libsrt rejects `bstats` on a disconnected, broken or closing socket
([source](https://github.com/CERALIVE/srt/blob/2b9443dd5481e5bc009b52c15d084a61b2f774b5/srtcore/core.cpp#L7746-L7751)).
Consequently success plus lower depth establishes an internally connected socket
and reduced backlog at the deadline. It does not prove receiver delivery or future
reachability. SRT can also remove queued packets through too-late packet drop
([statistics contract](https://github.com/CERALIVE/srt/blob/2b9443dd5481e5bc009b52c15d084a61b2f774b5/docs/API/statistics.md#L600-L614)).
The worker therefore resumes ordinary monitoring and sending; a subsequent real
failure still reconnects. This is not an ACK-confirmed delivery guarantee.

## Threshold assessment — separate tuning proposal, not implemented

`SND_BUF_ALARM_PKTS = 200`, ten stale-RTT samples and the 20 ms cadence are unchanged.
At 1316 payload bytes, 200 packets hold about 263 KB: approximately 350 ms at
6 Mbit/s, but 175 ms at 12 Mbit/s. That fixed packet count neither measures libsrt's
allocated capacity nor establishes a time-to-overflow bound. An unchanged RTT
estimate is not itself a last-ACK timestamp. The diagnostic now says **elevated
backlog**, not **saturating**.

For a separate measured tuning change:

- Use `byteAvailSndBuf` with the effective `SRTO_SNDBUF` capacity (matching units
  and libsrt's allocation accounting) to describe actual capacity pressure.
- For link-loss suspicion, combine sustained lack of ACK progress with queue
  growth/age and socket state. Correlate ACK activity with `pktSndDrop`/`byteSndDrop`
  so local expiry cannot masquerade as delivery.
- Calibrate observation duration and headroom across bitrates, latency settings,
  replay bursts and reverse-path interruptions. Use cumulative counters or a
  single sampling owner: the bitrate loop and egress worker both currently call
  `srt_bstats(clear=1)`, so independent delta readers would steal observations.

No replacement threshold or observation duration is justified by this fix's host
tests alone. Changing one here would conflate trigger tuning with the proven
unconditional-close defect.

## Regression evidence

Before any production edit, on integration parent `bdb050f` with only the new test:

```text
$ cargo test -p cerastream recovered_during_detector_backoff_keeps_the_original_socket -- --nocapture
egress link down: send buffer saturating (SRTO_SNDDATA) with a stale RTT
egress link up: transport resumed, replaying the catch-up window
assertion `left == right` failed: a recovered socket must not be closed
  left: 1
 right: 0
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 544 filtered out
```

After the fix, the survivability suite passes **48 tests**, including seven new
tests: recovered-backoff worker tests with and without a configured spool, the
dead-link worker test (failed first replacement followed by a successful retry),
and four virtual-clock deadline tests. The recovered worker tests assert zero
stop/start calls, resumed sending, a closed episode and byte-exact unsent-tail
delivery with no duplicate replay. The deadline tests exercise partial/full drain,
stalled/growing/invalid/absent depth, failed stats and a non-detector send failure;
they assert no probe/close at 999 ms and exactly one decision at 1000 ms.

```bash
cargo test -p cerastream engine::transport_survivability_tests -- --nocapture
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

Host gate environment: the initial workspace run failed the unrelated decodebin
pad-link test. A `GST_DEBUG=2` rerun showed automatic selection of `nvh264dec`,
which failed every frame with `CUDA_ERROR_NO_DEVICE`. This host has an installed
`openh264dec` factory but no `avdec_h264`. The host-only gate uses the
process-scoped `GST_PLUGIN_FEATURE_RANK=nvh264dec:0` override to exclude the
unusable CUDA decoder from autoplugging; it does not change a test, device config,
plugin installation or production decoder policy. The normal soak duration is
unchanged (`CERASTREAM_E2E_SECS` unset).

## Remaining scope

The synchronized capture below settles first-close direction, and the final rows
meet the one-hour criterion. The initial network packet-loss trigger and the separate
late-drop observation remain distinct from the engine's premature close; neither is
claimed fixed merely because a subsequent bounded row passes.

## Peer feedback during loss recovery (2026-09-13)

The subsequent Orange Pi HDMI H.265 drill settled close ordering with captures on
engine loopback, the board uplink and the receiver host, all with zero kernel capture
drops. The engine alarm at 08:45:42.312471 UTC preceded its loopback SHUTDOWN at
08:45:43.317236. The same packet left the uplink at .321587 and reached the receiver
at .322754; receiver input I/O error followed at .422355. Measured board-minus-host
clock bounds before/after the row fit inside [-1.733, +0.227] ms. The sender's
reconnect decision, not receiver termination, closed this session.

During that terminal interval, cumulative ACK progress stopped at a missing data
sequence, but repeated NAKs reached the engine. A frozen RTT is therefore not
equivalent to a silent peer. The initial alarm's pause was followed by catch-up and
another alarm. The follow-up feeds cumulative received ACK + NAK counts from the
existing SRT stats read into the detector; an advancing count resets its stale
window. No new socket operation, retry delay, queue threshold or wire field is added.
Missing/unchanged/regressed counters do not reset that window. This is evidence of
peer activity only, not a claim that outstanding media was delivered. Hard send
failures and the original reconnect-deadline fallback remain intact.

The detector regression first failed at tick 10 under a 60 ms peer-loss-report
cadence with depth 450 and RTT 22.641 ms. A separate production-worker regression
fails when the feedback-consumption line is removed. Existing deadline tests stay
unchanged. The one-hour H.265/H.264 acceptance rows are recorded below.

Encoded-frame comparison, not an average-rate inference: the failing H.265 row had
79 I-frames (median 188,358 B, maximum 296,792 B), while the retained prior H.264 row
had 930 (median 51,007 B, maximum 162,894 B). Both had exactly 120-frame GOP spacing.
The H.264 comparison is historical, not a simultaneous identical-scene control;
larger HEVC bursts are measured, but are not by themselves proof of the initial
packet-loss cause. The fixture has one active Ethernet uplink and establishes no
multi-link bonding result.

## One-hour board acceptance

Orange Pi 5+, sole HDMI capture `/dev/video0`, 3840×2160 at 60000/1001 fps,
one active board Ethernet uplink, SRTLA receiver followed by ffmpeg/ffprobe.
The receiver host's route is Wi-Fi: this is not an end-to-end wired fixture.
Receiver latency remained pinned at 1500 ms. No SRT buffer threshold, latency,
late-drop, retransmission setting, encoder GOP or driver setting was changed.

Candidate: `2026.9.2+30f2299`, running-executable SHA-256
`fcc13dfd76a832129d4777987434c7312ef4bccee8e5c6169bfab7bda03160ac`.
Built from the isolated branch based on `d3b80da`, deployed through the documented
staging route, explicitly restarted, and `/proc/<MainPID>/exe` hash-matched before
each Start. The following are separate complete rows, not stitched windows:

| Row (UTC Start click → receiver process exit) | Decoded span | Frames | RX loss / drop / NAK | Sender retransmissions |
|---|---:|---:|---|---:|
| H.264, 10:24:24 → 11:24:35 | 3604.984711 s | 216,084 | 891 / 0 / 250 | 1,254 |
| H.265, 11:25:36 → 12:25:46 | 3604.984711 s | 216,084 | 1,249 / 0 / 472 | 1,881 |

Both rows have the same complete-media-second FPS histogram: 216 seconds at
59 frames and 3,388 seconds at 60 frames. Maximum decoded PTS gap is 16.689 ms;
non-monotonic PTS and gaps over 25 ms are both zero. There are no steady-state
demux or decoder errors. ffmpeg logged parameter-set acquisition errors before
opening its output; those startup messages are retained and are not counted as
steady-state decode success. Every captured packet stream reported zero kernel
capture drops.

Both rows stopped **by design** at ffmpeg's 3605-second media limit. Packet evidence
shows receiver-origin SHUTDOWN at 11:24:34.156674 and 12:25:45.623420 respectively;
the engine's later send failure is the consequence of that planned close. No natural
termination beyond the limit is claimed. The actual ffmpeg/tee/ffprobe pipeline
statuses were `0 0 0`, captured immediately after that pipeline.

The same-candidate frame-size comparison retains 1,801 I-frames per row and exactly
120-frame GOP spacing: H.265 median/max 142,948/307,584 B versus H.264
64,116/155,872 B. Engine-to-proxy UDP traffic, including protocol headers and
retransmissions, averaged 3.264 versus 3.538 Mbit/s over the captures; its 10 ms
window p99/max was 7.504/72.896 versus 6.477/53.645 Mbit/s. These are wall-clock
transport bursts, not measurements at the MPP encoder's output pad.

### Failed runs remain failures

Before the follow-up, H.265 failed at 241.391 and 156.289 progress seconds; H.264
also failed naturally at 1629.111 decoded seconds. H.264 is therefore not immune;
the earlier 30-minute planned stops did not prove a codec-specific boundary.

The first full H.265 hour on `30f2299` stayed connected without a detector alarm or
reconnect but lost 17 packets, causing a 1.434778-second decoded gap. That row is a
media failure. The originals were present at board loopback and uplink, absent at
receiver ingress; repeated NAKs reached the engine but no corresponding retransmit
preceded sender DROPREQ. Stock libsrt 1.5.6's pending-original priority is consistent
with starvation, but continuous pending-original state was not instrumented, so
that library mechanism is **not a confirmed cause**. No tuning was used to hide it.
The unchanged-candidate H.265 repeat above passed despite 1,249 reported losses.

### Instrument resolution and restoration

Engine observation interposed only its existing stats calls; receiver stats used a
20 ms sampler, and both logged `srt_close` as an event. IPC subscriptions were
event-driven; sender telemetry retained its native one-second publication cadence,
with its stats file observed every 20 ms. Packet captures, not sample proximity,
settled first-close direction. Receiver sample p99 was below 21 ms in both final
rows, but isolated host scheduling gaps reached 55/136 ms; a strict maximum 50 ms
sampling guarantee is not claimed. Engine merged-sample maximum stayed below 23 ms.
The failed ordering row's measured clock bounds are above; final post-row
board-minus-host offsets were -1.324 ±0.579 ms and -1.791 ±0.540 ms.

After the drill, the candidate extension and instrumentation drop-in were removed,
and original config, capture state and authorized keys were byte-restored. Both
services were running on original `2026.9.2+5261ecc`; its running-executable SHA-256
again matched `01f48e13a53279179310ed8bfe2d4d947480c914c35cbc5be4fdeb6cdf00b096`.
This is validation evidence, not a release or device-image publication claim.
