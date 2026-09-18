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

`CERASTREAM_ALLOCATOR_POLICY` is parsed once in `main`, before engine/GStreamer/
Tokio workers. Unset means `system`, with no allocator API calls. Invalid values
fail startup; non-system policies are refused outside Linux/glibc.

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

No policy is enabled in packaging and no release/version/production dependency pin changes.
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
