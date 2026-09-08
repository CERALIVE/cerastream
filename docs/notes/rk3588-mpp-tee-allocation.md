# RK3588 preview-tee allocation loss

**Status: [PARTIAL] understood plugin defect; watchdog causality refuted; plugin fix pending.**

## Verdict

The Orange Pi 5+ test-source graph reaches `mpph265enc` without the encoder's
proposed allocator after the live-preview `tee`. The encoder consequently runs
`gst_mpp_enc_convert()` and performs a full software frame copy on every frame.
This is a real `gstreamer1.0-rockchip` allocation-contract defect, not a
cerastream watchdog-timeout setting and not something
`GST_MPP_ENC_ALIGNED_VSTRIDE=1` repairs.

The deterministic software-conversion path did **not** cause the post-stop
watchdog SIGABRT. The watchdog failure was reproduced independently by stalling
delivery while raw production continued, then fixed by making the first
unhealthy-to-healthy watchdog transition notify systemd immediately. Conversely,
the exact RGA nil-context flood occurred during healthy Rock 5B+ streams whose
delivered-frame counter, stop path, and watchdog all continued advancing.

The allocator loss remains a real performance defect owned by
`gstreamer-rockchip`; it is not a cerastream liveness defect and must not be used
to explain a scheduler timeout.

## Reproduction

On the released Orange engine, a normal authenticated `source=test`, 1080p30,
H.265 start produces continuous librga diagnostics from the first frame. A
60-second stream followed by an acknowledged stop retained the same PID through
the bounded post-stop observation in one rerun; the earlier release qualification
recorded a watchdog SIGABRT eleven seconds after stop.

The first candidate changed system-memory test/network legs to:

```text
v4l2convert capture-io-mode=dmabuf -> video/x-raw,format=NV12
```

That candidate streamed for 185 seconds, stopped successfully, and remained
healthy for another 190 seconds. It emitted no `RGA_BLIT fail`, `RGA_MMU`,
`frames-not-advancing`, watchdog timeout, or SIGABRT. It nevertheless emitted
5,583 `Try to use uninit rgaCtx=(nil)` lines, and a bounded
`GST_DEBUG=mppenc:5` probe reported `using software converted buffer` on every
sampled frame and zero `using imported buffer` frames. Generic dmabuf output was
therefore not the encoder's importable aligned pool.

The decisive follow-up combined that dmabuf candidate with:

```text
GST_MPP_ENC_ALIGNED_VSTRIDE=1
GST_DEBUG=mppenc:5
```

Across the 15-second admitted stream:

```text
using imported buffer=0
using RGA converted buffer=0
using software converted buffer=459
Try to use uninit rgaCtx=445
RGA_BLIT fail=0
RGA_MMU=0
```

The aligned-vstride hypothesis is therefore refuted. The environment switch did
not engage the RKVENC import path.

## Rock 5B+ longevity discriminator

A later Rock 5B+ observation initially looked like a v2026.8.6 regression: PID
`333920` emitted a tight `Try to use uninit rgaCtx=(nil)` burst at `06:08:24 UTC`,
then systemd sent SIGABRT for its 90-second watchdog timeout at `06:08:25`.
Package/process provenance shows that interpretation was wrong:

1. PID `333920` was already running during the `02:30 UTC` released-stack
   observation, when the board still ran cerastream v2026.8.4.
2. `dpkg` upgraded the package from `2026.8.4` to `2026.8.6` at
   `06:04:29-06:04:30`, four minutes before the abort.
3. The package postinst is deliberately reload-only: it runs
   `systemctl daemon-reload` and neither starts nor restarts the service. Replacing
   `/usr/bin/cerastream` therefore did not replace the already-executing image in
   PID `333920`.
4. Release tag `v2026.8.6` resolves to
   `3d367c6a2786127c309324501eb39fb4b281b387`, which includes the immediate
   recovery-notification scheduler fix. The first process launched after the
   abort started at `06:08:31` from that installed package.

After an explicit clean service restart, the packaged engine was exercised on one
PID (`1206863`) against a live local SRTLA receiver:

- A 60-second stream reported 122, 429, and 831 delivered frames at 10, 30, and
  55 seconds, each `healthy` and `advancing:true`. Stop acknowledged in 46 ms;
  health stayed exactly `idle` at +30, +90, and +180 seconds. The same window
  contained 1,231 RGA nil-context diagnostics and no watchdog failure.
- Ten further same-PID start/stop cycles all started, delivered 214-216 advancing
  frames at the active sample, stopped, and returned to idle. The RGA diagnostic
  appeared 903 times during cycles 9-10 after being absent in cycles 1-8, proving
  that accumulated process lifetime can change the plugin's native RGA state;
  those two cycles still delivered normally and the watchdog kept advancing.
- Threads and descriptors returned to their idle baselines (`16` and `54`). Idle
  RSS rose from 42,572 KiB to 79,332 KiB, with 52,036 KiB anonymous RSS. That is a
  separate retention signal; ten successful teardowns do not prove whether it is
  an unbounded leak or allocator/MPP caching, and it caused no observed liveness
  failure in this bounded drill.

The `06:08:25` abort was therefore the already-fixed v2026.8.4 watchdog recovery
race in a process the package upgrade had not activated. The adjacent RGA burst
was per-frame plugin fallback activity, not the watchdog's cause. Any package
qualification must restart the service after installation before attributing
runtime behavior to the newly installed version.

## Why this belongs in the plugin

The shipped plugin's source makes the boundary explicit:

1. `gst_mpp_enc_propose_allocation()` creates a video pool using the encoder's
   private `GstMppAllocator` and attaches MPP's horizontal/vertical alignment.
2. `GstTee` replaces downstream pools with a null pool, so that proposal cannot
   reach the producer once preview is spliced.
3. `gst_mpp_enc_convert()` accepts the input directly only when
   `gst_mpp_allocator_import_gst_memory()` succeeds **and** the source video meta
   matches the encoder's aligned `GstVideoInfo`.
4. Otherwise it allocates from its own MPP allocator and falls back through RGA
   to `gst_video_frame_copy()`. The board probe reached that final software-copy
   branch on every frame.

`GST_MPP_ENC_ALIGNED_VSTRIDE` is read directly by
`gst_mpp_enc_video_info_align()`; it is not a GObject element property, and
`gst-inspect-1.0 mpph265enc` exposes no equivalent property. cerastream could
only set it process-wide before plugin initialization. The hardware toggle proves
that doing so does not make the post-tee memory importable, so adding it to the
service environment would be a non-fix.

The proper implementation home is the first-party `gstreamer-rockchip` fork,
which is already distributed through the image platform layer's URL+SHA package
pin. A follow-up there must preserve a branch-local importable/aligned allocation
after `tee`, or make the encoder safely import/copy a generic dmabuf without the
per-frame software fallback. The exact design needs plugin-level tests and board
validation; this session does not guess at that patch.

## Required follow-up acceptance

A plugin follow-up is complete only when an RK3588 board proves all of these:

1. `GST_DEBUG=mppenc:5` reports `using imported buffer` for the program encoder
   after the preview tee, with zero `using software converted buffer` frames.
2. No `Try to use uninit rgaCtx`, `RGA_BLIT fail`, or `RGA_MMU` flood occurs.
3. Test source streams for at least 60 seconds, stop is acknowledged, and the
   same engine PID remains healthy for at least three minutes after stop.
4. Real capture and preview activation/deactivation retain their existing
   behavior and MPP throughput.
5. The image consumes the patched plugin through the existing platform-layer
   URL+SHA pin; it is not moved into cerastream's `.deb` or `REPOS`.

## Prior Orange cleanup

Both Orange experiments were fully reverted. Orange Pi 5+ ended on the packaged engine
SHA-256 `ffb531b494a3ff9683658b627a90a7d8cdbfa342ee9dfe3ef9cbd96bb98c425b`
and original config SHA-256
`2011438c51611b3da5aff496dc47fb4e1b604bc4b45de485c268c8bd2b6a93a7`.
`GST_DEBUG` and `GST_MPP_ENC_ALIGNED_VSTRIDE` were removed from the systemd
manager, temporary binaries/backups were deleted, and both services were active.

The Rock verification was also reverted exactly. `/opt/ceralive/config.json`
returned to SHA-256
`73b6e1ff8b2dbf88f63c47d4e7ab4c830bdddd65d3ab619d914b27a58b1223bd`,
mode `0600`, `root:root`, size 1,511, and its original timestamp. CeraUI was
restarted to reload it; both `ceralive.service` and `cerastream.service` were
active, authenticated stream health was exactly `idle`, and cerastream retained
PID `1206863`, `NRestarts=0`. The privileged backup and all six local lifecycle
inputs/transcripts/sample logs were removed. The pre-existing workstation receiver
processes were left untouched.
