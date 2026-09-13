# Preserve an SRT socket that recovers during reconnect backoff

Status: [EXISTS] — host-tested policy fix; board validation outstanding.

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

`engine/egress.rs` records the depth of a detector alarm and stops offering bytes
to the original socket during backoff, whether or not an optional disk spool is
configured. Already-engaged spooling can continue absorbing the ring's tail.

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

## Outstanding item-28 measurement

Capture synchronously: SRT packets on board loopback/uplink and host uplink/relay
loopback; the first SHUTDOWN direction; detector inputs and socket state at both
the alarm and reconnect deadline; and continuous timestamped sender telemetry.
That evidence must identify the **initial interruption**, not merely reconfirm the
engine's downstream close policy. It is a later board-validation step.
