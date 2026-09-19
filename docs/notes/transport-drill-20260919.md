# ADR-0009 recovery-drill interpretation — Rock, 2026-09-19

## Decision

No engine, plugin, MPP, retry, ring-size or watchdog-timeout change is warranted
by the three reported numeric failures. They are three distinct comparisons:

| Reported failure | Finding | Correction |
|---|---|---|
| Clean 184.244 ms vs 78 ms | Unmatched no-cut noise floors; not reconnect latency | Keep 78 ms as the measured HDMI/H.264 reference, not a universal synthetic H.265 bound |
| C2 33.100 s vs 38.17 s | Favourable media loss, plus an overlooked **existing** skip event | Extract skip events from the engine journal; do not infer their absence from positive ring credit |
| Spool failure +90.401 s vs +81.063 s | Cut phase relative to the watchdog's last ping | Compare timeout with the last accepted monotonic ping; preserve separate cut/failure/READY offsets |

This corrects interpretation, not historical measurements, and does not approve
the convergence plan's checklist. It is not a new performance bound. In
particular, source/rate-matched high-bitrate C1/C2 qualification remains separate.

## Fresh reproduction, before any correction

All six original cells were run once, **21:18–21:32 UTC**, under one canonical
Rock lock. The morning run's `board/link-cell.sh` and `analyze.pl` were reused
byte-for-byte: synthetic `test`, H.265 1920×1080/30, no audio, fixed configured
4500 kbps, both endpoints at 2000 or 8000 ms, 2/30/110/200-second port-scoped
outages, host receiver-growth admission, and a pre-armed nft removal timer.
The host launcher invokes the board wrapper directly instead of sourcing it;
its spool admission uses the morning harness's corrected growth poll. A separate
read-only one-second sampler captures systemd watchdog state. No runtime source
edit, package transaction, candidate install or reboot was performed.

| Fact | Value |
|---|---|
| Board / slot | Radxa ROCK 5B+, production B; both slots good, budgets 3/3 |
| Kernel | `7.2.0-ceralive-rk3588`, build epoch `1789515465` |
| Engine | released `2026.9.5+eb86f16`; SHA-256 `153031f13af907446b287bd52a39675376f06fc4ce80d6127d5bc91a266906f1` |
| Plugin | `1.14.4+ceralive.6`; MPP plugin SHA-256 `591aa2d637c7b95a2f22c93dfd755b3b06964e7ef9ab01083753d5f90237799b` |
| librga / MPP | `1.10.5+ceralive.1` / **unchanged** `1.5.0-1` |
| Boot ID | `de337536-cd4c-4ce3-852e-4af498cbb447`, unchanged during this run |

The morning's boot ID differs; another lane rebooted the board between runs.
This is a fresh reproduction on the same released userspace/kernel identities,
not a continuous-uptime before/after code experiment.

| Cell | Fresh wall gap | Fresh video PTS max gap | Restarts | Observed skip events |
|---|---:|---:|---:|---:|
| clean | 0.105814 s | 0.033344 s, **zero gaps** | 0 | 0 |
| C1, 2000 ms | 6.190006 s | 4.133322 s | 0 | 0 |
| C1, 8000 ms | 7.157419 s | 2.033344 s | 0 | 0 |
| C2, 30 s / 8000 ms | 40.307644 s | 41.266656 s | 0 | 4 |
| C3, 110 s | no post-cut media | pre-cut media only | 1 | 9 |
| spool, 200 s | no post-cut media | pre-cut media only | 1 | 0 |

Every pcap reports **zero capture drops**. All four short cells retain the same
engine PID. Do not conceal the fresh C1-wide media gap or C2 wall gap: both exceed
the historical ±10% point comparison. Conversely, the morning's *low* C2-media
failure does **not** reproduce numerically: this run's media delta is +8.11%,
inside that symmetric band, without a code change. A blanket timing PASS is
not claimed.

## Clean: identify the quantity before looking for a bottleneck

ADR §1.5's 78 ms was achieved on Rock with HDMI/H.264 and program audio; §8.1
reproduced it on engine `2026.7.2+313132d`. It is not an unachievable hardware
requirement. It is also **not a reconnect measurement**: there is no cut, no
transport-down event, no restart and no missing media in either September 19
synthetic clean cell.

The fresh receiver has **2412 video access units over 80.399989 s**, but only
**1233 SRT media datagrams**, and a measured TS bitrate of **161717 bits/s**.
The configured 4500 kbps is not the delivered rate. The program's
`engine/encode.rs` sets `mpegtsmux alignment=7`, grouping 188-byte TS packets into
1316-byte output buffers; compressed small frames do not require one datagram
apiece. Datagram gaps and 33.33 ms frame PTS cadence therefore measure different
things. Zero PTS gaps is the independent continuity control, not an excuse to
erase the observed wall maximum.

The prior September 15 BRIO run measured 1.655169 s wall / 1.066667 s PTS / three
CC gaps on `2026.9.2+5261ecc`, plugin `.5`, librga R0 and another slot. That was
a real continuity failure, but it is **not** a prior-passing baseline for this
synthetic fixture. September 18 also explicitly warned that its synthetic
4500-kbps ceiling was not a matched delivered stimulus. There is no demonstrated
78-ms pass for this exact September fixture/tuple in that history. The present
evidence does not isolate how much of the morning 184 ms maximum was source
batching versus host/network scheduling; it does rule out interpreting that
no-cut number as DNS, handshake or encoder-reinitialization latency.

## C2: the instrument already shipped

At release `eb86f1692352027f21b40b04938ca4f66d66cf22` and this documentation's
base, `CatchUpRing::skip_to_live()` increments `RingStats::skip_to_live` exactly
when it atomically discards the aged unsent backlog. The worker immediately logs:

```text
egress backlog aged past the catch-up window; resuming at live
```

This message is not the five-second-rate-limited link-down message. One emitted
line corresponds to one successful skip. The counter is internal, not an IPC
field, but the journal is already an available instrument. Capacity-driven
producer eviction increments `dropped_unsent`, not `skip_to_live`, and must not
be conflated with this event. Neither field is newly added here.

The morning report's saved `engine-final.jsonl` contains:

| Event | Morning offset from cut | Fresh offset from cut |
|---|---:|---:|
| hard send failure / link down | +5.093675 s | +5.107673 s |
| skip 1 | +13.104533 s | +13.119248 s |
| skip 2 | +21.136017 s | +21.211803 s |
| skip 3 | +30.172964 s | +30.189506 s |
| skip 4 | **absent in captured interval** | +38.208407 s |
| link up | +38.201688 s | +40.239018 s |

Thus the suggested "positive ring credit means no skip" explanation is false:
the morning returned 5.137 s of retained media **after three previous skips**.
The fresh reconnect completes later and crosses another whole-window discard;
the media gap increases by **8.166656 s**, not merely the ~2 s change in wall
recovery. This is consistent with the existing discrete age policy and timing
of blocking connect attempts, not a need to intentionally discard more media
in the morning run. Both captures show skip-to-live and resumed media without
restart. They do not prove identical tail loss, receiver playout or throughput
for a high-bitrate HDMI source.

### Reproducible extraction (read-only, no engine rebuild)

Capture `journalctl -u cerastream -b -o json --no-pager` through the approved
board wrapper; save the whole boot rather than just grepping the current ring
buffer. Record the cell's start/end epochs and the engine PID, and select that
boot and interval. For example, with the **morning** journal at `engine.jsonl`:

```sh
jq -s --arg boot fada7349226749b8ad4c2ec47eefee99 --arg pid 607463 \
  --argjson start 1789808639594267 --argjson end 1789808733179795 '
  [.[] | select(._BOOT_ID == $boot and ._PID == $pid)
       | select((.__REALTIME_TIMESTAMP | tonumber) >= $start
            and (.__REALTIME_TIMESTAMP | tonumber) <= $end)] as $rows
  | if ($rows | length) == 0 then error("no matching engine coverage")
    else {engine_records: ($rows | length),
          observed_skip_events: ([$rows[] | select(.MESSAGE ==
            "egress backlog aged past the catch-up window; resuming at live")]
            | length)} end' engine.jsonl
```

This returns **3** observed skip events, not zero. The fresh C2 journal with
boot `de337536cd4c4ce3852e4af498cbb447`, PID `784`, and interval
`1789852933415393..1789853026974365` returns **4**. The query deliberately refuses
an empty scope. A nonempty scope alone does not prove full journal coverage:
check capture boundaries, rotation and suppression separately. Treat counts from
incomplete logs as lower bounds, and absence as unknown rather than silently
inventing a zero counter. The precise message is version-scoped: verify the
emitter when changing the tested engine.

## Spool: systemd exposes the clock that matters

`FrameLiveness` records successful `transport.send()` calls, not writes retained
in RAM or disk, and not receiver-confirmed delivery. Before libsrt reports the
failure, it can still accept bytes into its own buffer (§3). After the last
successful send, the three-second stall threshold expires and the next scheduled
watchdog attempt is withheld. Attempts are 30 s apart; systemd's 90 s deadline
is relative to the last **accepted ping**, not the cut or first withholding log.

The additional sampler reads `MainPID`, `NRestarts`, `WatchdogUSec` and
`WatchdogTimestampMonotonic` once per second, alongside wall time and uptime.
The journal supplies exact timeout/failure/READY timestamps in the same boot.

| Quantity | Fresh C3 | Fresh spool |
|---|---:|---:|
| last accepted ping, approximately relative to cut | +0.996 s | +0.259 s |
| timeout minus last accepted ping, monotonic | **90.052441 s** | **90.028149 s** |
| cut → timeout | 91.049276 s | 90.284032 s |
| cut → failed/watchdog | 91.056004 s | 90.290381 s |
| cut → READY | 96.618910 s | 96.055824 s |

The relative ping estimates include shell sampling/uptime-read skew; the
timeout-minus-ping differences use systemd/journal monotonic microseconds directly.
The last ping stays fixed throughout disk absorption; the spool retains
**1,733,160 bytes** before the expected watchdog kill. Withholding is recorded at
cut +30.343907 and +60.497318 s. No spool-specific 81-second knob exists. The
July 81.063 s observation and September 90.4 s observation fall inside the ADR's
already-recorded 75.6–99.1 s *observed* range; that sample range is not itself a
universal timing guarantee. A phase-independent check captures the actual
configured watchdog and its accepted ping, then observes the kill and return to
idle. This still does not exercise the reconnect-exhausted branch: as §8.1.3
already states, the watchdog preempts its longer retry budget.

## Evidence and restoration

The image-pipeline workspace retains the full evidence at
`.omo/evidence/task-31-recovery-causes-20260919/`:

- `baseline/*.analysis.json`, recordings and pcaps: unchanged original analyzer.
- `baseline/board/*.journal.jsonl` and `*.watchdog.log`: fresh diagnostics.
- `morning-causes.jsonl`: scoped extraction of the earlier run's existing journal.
- `baseline/causes.jsonl`: fresh skip events and monotonic watchdog arithmetic.
- `run-baseline.sh`, `watch.sh`, `restore.sh`, `causes.pl`: exact launcher and
  supplemental read-only analysis; original cell/analyzer hashes are recorded.
- `baseline/restoration.log`: **RESTORATION_PASS**, original state archive
  byte-identical, packaged engine verification empty, installed engine/config/
  plugin/MPP hashes unchanged, B booted/activated, both slots good 3/3, taint 0,
  engine/UI active, no failed units, no drill table/drop-in/spool/transient units.

The board scratch directory was exported and removed, and the wrapper released
its lock normally. OPi was never contacted. No hardware before/after *fix* is
claimed: the correction consumes telemetry that already existed on the released
engine. No deployment was necessary, so neither active nor inactive slot was
modified.
