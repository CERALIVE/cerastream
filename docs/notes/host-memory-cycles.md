# Host lifecycle ownership and allocator policy

Item 31's literal `RSS slope <= 0` row remains **open**. No resident-byte budget
is adopted here. The two RGA ownership leaks were fixed in gstreamer-rockchip
#37/#38; the later Rock campaign ruled out a third accumulating allocation site.
This change does not reopen that hunt.

## A runnable, non-vacuous ownership criterion

```sh
python3 scripts/check_memory_cycles.py check /tmp/cerastream-memory-unique-run
```

Use a new output directory per run; existing transcripts are never overwritten.
The CI Rust job runs this command separately from nextest, because a process-wide
GStreamer tracer cannot run alongside unrelated tests in a shared libtest process.
It requires Linux procfs, the normal Rust/GStreamer build prerequisites,
`fallbackswitch`, x264 and the MPEG-TS plugins. Missing prerequisites fail, not skip.

The probe drives real `EngineControl::start/stop`, synthetic 1280x720/30 video,
the Generic H.264 encoder and MPEG-TS appsink. Only transport is replaced by a
counting sink; each cycle must deliver three nonempty encoded TS chunks. Audio
is explicitly video-only, preview has no consumer, and no device monitor starts.

For every stop, creations must have occurred and cumulative creations must equal
destructions for **pipelines and buffer pools**. The tracer also observes allocator
objects and checks them when exercised. This host uses a process-global system
allocator initialized before tracking: `allocator_exercised=false` explicitly
means the per-cycle allocator arm was **not exercised**, not an RGA allocator pass.
The address map contains only outstanding identities, removes them on destruction,
and refuses reused-live addresses. It neither enumerates allocation sites nor
uses glibc `uordblks` as a live-payload count.

The same checker must reject a second process that retains one real pool per
cycle: survivors 1/2/3, nonzero exit. A compilation failure, missing sample, missing
counter, unchanged counter, or unrelated panic is not a successful negative control.
The normal 20-cycle process must pass. No RSS observation can excuse a survivor.
An isolated allocator control also constructs three fresh DMA-BUF allocator
objects (no device or FD is opened): the same checker rejects retained counts 1/2/3, then
observes 3 destructions after releasing the handles. That tests the allocator
instrument without pretending the synthetic engine created an RGA allocator.
This is stronger than a slope test **for the observed ownership classes**; it is
not an all-heap leak detector and does not claim plugin behavior unavailable here.

## Product-side opt-in allocator experiment

This section records the original experiment. The newer production default is
[`periodic`](allocator-maintenance.md): Linux/glibc trims on a 30-second cadence
and after ordinary session destruction. The five explicit profiles below retain
their allocator effects, so the historical comparison remains reproducible.

`CERASTREAM_ALLOCATOR_POLICY` is parsed once in `main`, before engine/GStreamer/
Tokio workers. At the time of this experiment, unset meant `system`, with no
allocator API calls. Invalid values fail startup; explicitly requested non-system
policies are refused outside Linux/glibc, where unset still selects `system`.

| Value | Startup `mallopt` | After ordinary stop/shutdown session destruction |
|---|---|---|
| `system` | none | none |
| `arena` | `M_ARENA_MAX=4` | none |
| `thresholds` | `M_TRIM_THRESHOLD=131072`, `M_MMAP_THRESHOLD=131072` | none |
| `trim` | none | `malloc_trim(0)` |
| `combined` | all three settings above | `malloc_trim(0)` |

The call runs on the existing blocking teardown worker, **after `drop(session)`**.
The bounded config-change teardown is unchanged; no trim is inserted into a live
stream or into that transaction's published deadline. Trim returning zero means
no pages were releasable, not an error. A test-only call counter proves the stop
hook ran once per stopped session on trim profiles and zero times otherwise.

No policy override is enabled in packaging and no release/version/production dependency pin changes.
The matching GStreamer allocators binding is test-only, for the negative control.
Combined tuning is **opt-in**, not a new device default: an arena cap can increase
contention, fixed thresholds disable glibc's adaptive thresholds, and trimming
can cost time or have no effect on cached chunks. Host cycle latency is recorded;
sustained hardware throughput/preview contention still needs qualification.

References: [mallopt(3)](https://man7.org/linux/man-pages/man3/mallopt.3.html),
[malloc_trim(3)](https://man7.org/linux/man-pages/man3/malloc_trim.3.html).

## Fixed before/after measurement

```sh
python3 scripts/check_memory_cycles.py measure /tmp/cerastream-memory-matrix-unique
```

Three fresh-process repetitions of the five policies, in normal, reversed and
rotated order: 4,800 cycles. The sampler only reads post-stop
`/proc/self/smaps_rollup` `Rss:`. It never tunes or trims. All 320 samples stay in
each transcript. `summary.csv` reports OLS slopes for the **first 20** and all
320 cycles, endpoints, maximum RSS and median cycle time. Cycle 0 is separately
recorded, not fitted: it is not a completed stream. No warmup samples are removed.
Ambient malloc/preload/tracer overrides are refused rather than silently erased.

2026-09-18, x86-64, glibc 2.44, GStreamer 1.28.7, debug test build:

| Policy | First-20 slopes, three runs (KiB/cycle) | Median 20 | Median 320 |
|---|---|---:|---:|
| system | 1419.368, 1840.277, 2285.311 | 1840.277 | 165.620 |
| arena | 279.711, 1924.902, 2650.674 | 1924.902 | 98.534 |
| thresholds | 294.283, 249.988, 304.033 | 294.283 | 22.243 |
| trim | 312.728, 89.949, 997.137 | 312.728 | -38.620 |
| combined | 41.976, 49.976, 33.296 | 41.976 | 3.431 |

Predeclared collapse rule: all treatment first-20 slopes below all system slopes,
and median reduced at least 75%; otherwise `NO-MEASURABLE-GAIN` under this rule.
Combined is **COLLAPSES-RESIDUAL**, a 97.719% median reduction. Thresholds and
trim also meet the rule; arena alone is **NO-MEASURABLE-GAIN** in the acceptance
window despite lower long-window slope. This does not mean statistical equality.
Combined's maximum post-stop resident size across all three 320-cycle runs was
34,708 KiB; that is a measurement, **not a passing budget**. All ownership runs
balanced 320 pipelines and 960 pools. These short Generic/x264 cycles are not
the Rock's two-source RGA/H.265 composition workload; their slopes are not
comparable to its +94.854 KiB/cycle.

## Two gaps remain open

1. **Fragmentation is not proven.** Neither RSS reclamation nor the Rock's tcache
   accounting proves free chunks failed to satisfy requests. Closing that claim
   requires direct request-size/free-chunk/reuse evidence, not another RSS fit.
2. **Coverage does not transfer.** The Rock receipt was synthetic plugin ownership,
   not full cerastream IPC/preview/transport. This host probe adds real engine
   lifecycle coverage but uses counting egress and no preview/IPC clients. Closing
   the full row requires artifact-bound real IPC, preview and transport lifecycle
   evidence on each required board, including independent OPi evidence. None is
   inferred here and no board was contacted for this work.

   Gap 2's OPi half was measured on 2026-09-19; see the next section. Gap 1 is
   untouched by it.

## Real-board follow-up (2026-09-19): the growth is allocator high-water mark

Everything above this heading was measured on a synthetic x86-64 host harness and
said so. This section is the real-hardware measurement that the earlier sections
explicitly did not have. It was taken on the shipped, untuned engine, under the
full IPC/preview/transport lifecycle on real capture hardware.

**Verdict: the post-stop RSS growth is glibc allocator high-water mark. It is
reclaimable and it is not a leak.** The mechanism is ordinary glibc behavior
(per-thread arenas keep freed chunks resident until trimmed); what is new is that
it is now measured, on the board, as the cause of the specific slope this note
has been tracking. Nothing here is a novel allocator finding.

### Tuple and method

- Board: Orange Pi 5 Plus (OPi). `cerastream 2026.9.5` (sha `153031f13af…`),
  kernel `7.2.0-ceralive-rk3588`, released librga R1 `1.10.5+ceralive.1`,
  gstreamer-rockchip plugin `.6`, `librockchip-mpp1 1.5.0-1`,
  `gstreamer1.0-libuvcsrc 2026.9.0`, boot id `6c11aa3d…`, kernel taint 0
  throughout. Same boot id as the 40-cycle census that preceded it, so this is a
  controlled continuation, not a fresh board state.
- Workload: real HDMI (`/dev/video0`, `snps_hdmirx`, locked 3840x2160) plus a
  Logitech BRIO (`/dev/video1`) in `composition.pip-top-right`, driven over the
  real control IPC. 602 to 604 decoded HEVC frames per cycle.
- Run `run-20260919T063921Z`, `RUN_DONE rc=0`. 55 cycles: 40 pristine, then 10,
  then 5, with a `malloc_trim(0)` between blocks. 0 cycles INVALID. One engine
  PID (`965435`).
- Instrument: a `malloc_census.so` shim (sha256 `70d78b8680e3656b…`) that exports
  no symbols and interposes nothing. It reads `mallinfo2()` and calls
  `malloc_trim(0)` on `SIGRTMIN+0` (34) and `SIGRTMIN+1` (35), signal numbers read
  off the board rather than assumed (cerastream owns SIGUSR1 for its debug-stall
  hook and was never at risk). Armed through a runtime-only
  `/run/systemd/system/cerastream.service.d/95-allocator-census.conf` drop-in;
  the A/B slot was never touched and the shim was confirmed unmapped afterwards.
- The shim did not change what it measured. All-40 OLS `+357.883` KiB/cycle
  against the prior unshimmed run's `+343.417`; steady-state c11 to 40 `+148.181`
  [+87.35, +209.01] against `+178.051` [+150.66, +205.45], overlapping CIs.
  Threads 24 = 23+1 and fds 57 = 55+2, both constant with slope `0.0000`: the
  shim is a constant offset (its one thread and two `FILE*`s), not a growth
  source.

### Decomposition of the pristine 40-cycle growth

Total post-stop RSS growth over cycles 1 to 40: **+20,400 KiB**.

| Component | Delta | Share | Meaning |
|---|---:|---:|---|
| `fordblks` | +17,129 KiB | 84.0 % | free chunks held by arenas, not in use |
| `uordblks` | +511 KiB | 2.5 % | live allocations |
| `hblkhd` | 0 (constant 736 KiB) | 0 % | mmap'd chunks |
| non-malloc RSS | +2,760 KiB | 13.5 % | everything `mallinfo2` cannot see |

`uordblks` on the pre-registered steady-state window (c11 to 40) grows
**+6.60 KiB/cycle** (t=17.37), late/whole ratio 0.42, so it is saturating. Its
share of the steady-state RSS slope is 6.60 / 148.181 = 4.45 %. The analyser's
verdict on the pristine cohort is NOT LIVE.

The non-malloc component was checked rather than assumed. `mallinfo2` is blind to
direct `mmap` (MPP/RGA, dma-buf, thread stacks), and the tool warned that malloc
covered only 52.5 % of RSS. The blind half was computed per cycle as
`VmRSS - arena - hblkhd`: 27,044 KiB at c1, 26,168 at c10, 30,028 at c20, 29,804
at c40, **28,580 at c55**, lower at c55 than at c20. It is step-then-flat and
declining, not growing. `VmSize` was perfectly constant at 2,395,572 kB from c10
to c40, reproducing the prior run, and dma-buf objects were 0 after every stop.

### The decisive measurement: four independent trims

`malloc_trim(0)` cannot free live memory, so `uordblks` must not move across a
trim. It was **byte-identical before and after all four calls**. That control is
what makes the RSS deltas readable.

| Trim after | RSS returned | Share of free pool |
|---|---:|---:|
| 3 cycles (throwaway validation engine) | 8,560 KiB | 54.7 % |
| 40 cycles | **12,832 KiB = 12.53 MiB** (RSS 62,732 to 49,900) | 48.8 % |
| 50 cycles | 11,996 KiB | 46.5 % |
| 55 cycles | 11,708 KiB | 49.0 % |

The 12,832 KiB reclaimed after 40 cycles is **62.9 % of this run's own 40-cycle
growth** and **66.9 % of the 19,188 KiB the preceding unshimmed 40-cycle census
measured**, released by one call, repeatably, after the series had appeared to
plateau.

Regrowth closes the argument. **One** cycle after the 40-cycle trim recovered
76 % of what the trim released (c41 = 59,628 KiB from 49,900), and one cycle
after the 50-cycle trim recovered 92 % (c51 = 60,068 from 49,084). Freed leaked
memory does not come back; a working set does. The pre-registered prediction
expected regrowth over 5 to 10 cycles, and the observed single-cycle recovery is
the stronger form of the same signature.

### Three readings that look wrong and are not

1. `fordblks` barely moves across a trim while RSS drops about 12 MiB (identical
   at tags 911 and 921). That is the high-water signature, not a contradiction:
   `malloc_trim` applies `MADV_DONTNEED` to whole free pages inside free chunks,
   so the chunks stay on the free lists and only their residency is given up. An
   unchanged `fordblks` does not mean the trim did nothing.
2. `heaps` = **33, constant across all 55 cycles**. The pre-registered prediction
   said 8 to 16. The miss is the mechanism: 33 per-arena free pools, each trimmed
   independently, is exactly what produces a ~25.6 MiB `fordblks`
   (`fordblks/arena` = 81.4 %). That is the quantity `M_ARENA_MAX` and
   `M_TRIM_THRESHOLD` act on, and it is consistent with the host-only 97.719 %
   slope reduction the `combined` policy showed above.
3. The 52.5 % malloc-coverage warning was closed by the non-malloc computation in
   the previous section, not by argument.

### Pre-registered falsification test

Scored 6/7. Ratio 0.42 < 0.50 PASS; `uordblks` slope 6.60 < 36 KiB/cycle PASS;
arena count 33 vs 8 to 16 MISS (see above); `fordblks` 25.6 MiB >= 8 PASS;
`fordblks/arena` 81.4 % >= 20 % PASS; trim 12.53 MiB inside the predicted 8 to
20 MiB band PASS; regrowth in 1 cycle vs 5 to 10 PASS. The falsifier
(`uordblks` >= 89 KiB/cycle AND ratio >= 0.50) was not met: the steady slope is
13.5x below that threshold, the final-15-cycle slope 60.5x below it.

### What this settles, and what it does not

- **Settled:** the positive post-stop RSS slope on this board and tuple has a
  measured, non-leak cause. This is real-board evidence for the same mechanism the
  host-only experiment above measured on a synthetic harness, and it supersedes
  that experiment's "not board-tested" caveat for the OPi full-IPC workload.
- **Not settled: the `RSS slope <= 0` acceptance row.** It still fails as
  literally written (`+357.883` KiB/cycle all-40, `+148.181` steady-state). This
  finding explains why the slope is positive; it does not make the numeric
  criterion pass, and no criterion, threshold or cycle count was changed. The
  proposed replacement criterion and the 64 MiB resident budget remain
  owner-gated and unadopted.
- **Not flat:** `uordblks` grows +6.60 KiB/cycle steady and +1.47 KiB/cycle over
  the final 15 cycles (c40 6,008 to c55 6,030 KiB, +22 KiB total). That is
  consistent in magnitude with the already-recorded ~2.6 KiB/cycle clean-teardown
  residue and far below the falsification threshold, but it is non-zero. Whether
  it is bounded over thousands of cycles is not answered here.
- **Not board-validated: the remediation.** `CERASTREAM_ALLOCATOR_POLICY=combined`
  (the opt-in above) is the available lever if the free-pool footprint is ever
  worth reducing operationally. This run measured the **shipped, untuned**
  allocator only. The policy has not been tried on this board or tuple, and its
  throughput and preview-contention cost on hardware is unmeasured. That is a
  clearly separate follow-up, not something this note claims.
- **Not transferred:** one board, one tuple, one 55-cycle run. Nothing here
  qualifies a Rock, another tuple or a fresh image. Gap 1 (fragmentation) is
  untouched.

### Harness note for future RSS-domain cohorts

This run verified each session's decoded-frame count with `ffprobe` inline and
deleted the `.ts` afterwards, forced by disk (55 files of ~11 MB against
1,078,268 KiB free). That reclaims clean file-backed pages between cycles and
made this run's `VmRSS` noisier (residual sd 3,085 KiB). It cannot perturb the
allocator counters, which are bookkeeping rather than residency, so the verdict
stands. A future cohort whose primary variable is RSS must keep the
batch-verify-at-end pattern.

Evidence lives in the image-pipeline orchestration tree:
`.omo/evidence/task-31-opi-allocator-census-20260919/REPORT.md` and
`run-20260919T063921Z/{board.tar,census-out/cerastream.965435.tsv,census-out/cerastream.965435.xml}`,
plus `analysis-census.log` and `analysis-rss.json`. Instrument source:
`cerastream-rss-classification/allocator-census/`.
