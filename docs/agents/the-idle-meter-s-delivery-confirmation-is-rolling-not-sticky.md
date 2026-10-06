<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## THE IDLE METER'S DELIVERY CONFIRMATION IS ROLLING, NOT STICKY (2026-08-31) [EXISTS]

ADR-0007 §10 demotes a candidate that owns its sidecar for `SILENT_PROBE_WINDOW`
(2 s) without delivering a sample. That judgement was gated on
`AudioMeterHost::produced_level`, which is **sticky for the host's whole lifetime** —
so a proxy that delivered even ONCE was exempt from every later delivery window,
forever. The hole is narrow and it is exactly the failure the board hits.

**The observed state.** On system-mode PipeWire, a sidecar proxy connects to the
correct target, reports `sidecar_open=true` and `device_error=false`, and then
receives no process callbacks: it was never uncorked into a useful schedule. The
existing 2 s demotion plus the one fresh-proxy retry already recover an INITIAL
scheduling miss. What nothing recovered was a proxy that delivered and LATER lost
its callbacks — `produced_level` stayed true, demotion could never reconsider it,
no `unavailable` frame was emitted, and only a service restart created a new host.
Measured on a Rock 5B+: CeraUI's bridge logged
`no audio level for 2500 ms while hw:CARD=…i2s-hifi is selected` every 30–32 s for
over an hour, with the engine believing the meter was healthy.

**The fix is a rolling clock, not a new state.** Every valid sidecar sample records
`last_sidecar_delivery`, and `Live::is_untriggered` measures the 2 s window from the
LATER of (a) the start of the current ownership window and (b) that timestamp. So an
initially unscheduled proxy still gets the existing decision, a once-working proxy
that stops gets the SAME decision, PipeWire still gets exactly one fresh-proxy retry,
a second silent proxy is parked with the existing `no_device` reason, and all-demoted
candidates still re-arm after `SILENT_RETRY_WINDOW` (10 s).

**Nothing else moved, and that is the point.** No lease state, no transition, no
timer constant, and — read this before reaching for ADR-0007 — **no new
`UnavailableReason`**. The ADR needs no amendment: §10's rule is unchanged, only the
clock it reads. `produced_level` survives as lifetime evidence for diagnostics and
the existing fake-factory tables; it is simply no longer the selection health signal.

Regression lock:
`a_pipewire_proxy_that_delivered_then_lost_scheduling_is_retried_and_parked_honestly`
(inline in `engine/audio_meter.rs`) drives a fake that delivers one real two-channel
level and then returns `None` forever. Pre-fix it recorded ONE open; post-fix it
records two opens and an honest `unavailable`.

Board evidence: a 15-minute idle soak on the HDMI-RX PipeWire target, with PipeWire
and WirePlumber restarted immediately before engine start to exercise the startup
race rather than hide it behind a warm daemon, logged **zero** `no audio level for
2500 ms` occurrences and zero service restarts. That soak ran a cross-built
validation binary — **pending release drill**.

**Not fixed here, deliberately.** Kernel HDMI-audio warnings can accompany signal
transitions (`snps_hdmirx …: hdmirx_delayed_work_audio: audio underflow 0x2000000,
with fs valid 48000`). That is a source-robustness observation, not a meter defect,
and this change does not act on it.

