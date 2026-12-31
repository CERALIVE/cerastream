<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## A COMPOSITION PRIMARY LOSS IS ONE FAULT, NOT ONE PER LEG (2026-09-19) [EXISTS — host-verified, physical cable test still owed]

Pulling the HDMI cable during a live HDMI+BRIO composition killed the session
permanently, 2/2 physical runs on the OPi (`cerastream 2026.9.5`, kernel
`7.2.0-ceralive-rk3588`): `pipeline_playing` flipped to `false` and stayed there,
`frames_emitted` froze byte-identically across every later status tick, and
reconnecting the cable recovered nothing even though `list-devices` showed the
receiver relocked. Two defects, one trigger.

**The trigger is an upstream GstAggregator invariant.** `rgacompositor` answers a
missing primary frame with `GST_ELEMENT_ERROR` +`GST_FLOW_NOT_NEGOTIATED`
(`gstrgacompositor.c:639-649`, `:729-736`). `gst_aggregator_aggregate_func` then
calls `gst_aggregator_pad_set_flushing` on **every** sink pad
(`gstaggregator.c:1540-1551`), so the untouched secondary's chain function returns
that same flow error upstream and its leg posts its own `Internal data stream
error`. One physical event, one error per leg.

- **Misattribution.** That follow-on error was attributed to the secondary and
  degraded it, so the physically untouched BRIO was torn out of the graph and
  reported `capture input unavailable`. The engine now LATCHES the fault
  (`CompositionSession::down`) and dispositions every later leg error in that
  session `AlreadyDegraded` — nothing published, nothing degraded.
- **Non-recovery.** The composition primary was dispositioned `Surface`, so
  `degrade_capture_leg` never ran for it and it never entered `degraded_inputs` —
  the only input to `plan_rejoins`. An onboard HDMI-RX never leaves the device
  registry either (losing cable signal is not a device-vanish event), so
  `reconcile_capture_legs` could not see it as torn down. The primary sat in
  exactly the untracked limbo `capture_rebind/bus_error.rs` was written to
  abolish. `BusErrorDisposition::CompositionFault` now records it, and the
  existing rejoin machinery owns recovery; a returning signal's
  `V4L2_EVENT_SOURCE_CHANGE` resets the attempt budget through the untouched
  `source_change.rs` path.

**A compositor refusal and a primary-leg error are the SAME fault**, whichever
element reports first; both resolve to `CompositionFault` and both degrade the
primary. A compositor-origin error is recognised by object IDENTITY against the
session's own compositor handle (`names_element`), never by matching the message
text — the element is `video_compositor`, not a `capleg:` element, so
`attribute_bus_error` correctly returns `None` for it and an encoder or mux error
in the same session still surfaces unchanged. While the uplink is down, an error
that names neither a camera nor the compositor is put down to the lost connection.
A compositor refusal is this fault then too.

**The primary's rejoin also rebuilds the secondary, and that is not optional.**
The secondary's aggregator pad is still latched at `NOT_NEGOTIATED` — only a
freshly requested pad or a `STREAM_START` clears one
(`gstaggregator.c:1965-1985`) — and its source task already stopped on that flow
return. A composition restarted with only a fresh primary refuses the very next
frame. `Session::resume_composition` therefore degrades the stale secondary
SILENTLY when the primary rejoins, so the next tick re-requests its pad; it is
part of the primary's recovery, not an independent capture failure, and reporting
it as one is the misattribution this path exists to remove.

A genuine secondary-only failure against a HEALTHY compositor is unchanged: it
still degrades the secondary alone and the composition continues primary-only.

**Verification boundary, stated plainly.** Nine tests cover this (the pure
disposition table plus six session-level cases driving real `Error` messages
through the real `bus_loop` + `CaptureErrorRouter`), and all three halves of the
fix are mutation-verified. **No physical cable pull has been performed against
the fix.** `snps_hdmirx` on this kernel exposes no software "simulate no signal"
facility — its only module parameter is `debug` (log verbosity),
`power_present` is read-only, and the device exposes no writable HPD knob — and a
driver unbind removes `/dev/video0` entirely, which is a device-vanish event and
therefore a different condition. A real operator-performed unplug/replug on an
HDMI+BRIO composition remains the acceptance step before this is closed.

**Superseded in part, 2026-12-30.** A primary that is lost itself is no longer the same
fault as a compositor refusal when the compositor has `inset-alone`: it is covered in the
running graph ([rules](rk3588-composition-is-a-distinct-session-mode.md)). Since plugin
#45 a missing primary picture is no error either. The compositor just sends nothing for
that interval, and the healthy camera goes on. Its later errors are known by the elements
of the closed camera (`CompositionSession::closed`), not by the latch.

**Superseded in part, 2026-09-23.** The latch above is still exactly what EVERY
primary-loss trigger takes — a genuine compositor-origin refusal, an attributed
primary-leg vanish, and an attributed primary-leg bus error all latch down
identically. What changed is what happens AFTER the latch: the session no
longer sits there until a rejoin. If the primary has not rejoined within a
grace period, an internal transition suspends the session to the secondary
alone. See the next section. (An intermediate design additionally kept the
compositor producing black-with-overlay output DURING the latch via an
in-graph floor; that floor was reverted at todo 17 — its board-verification
row was OWED with no board access — so the latch is once again a genuine
output freeze, matching this section's own original wording above.)

