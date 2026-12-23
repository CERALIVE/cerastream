# Program keyframe request routing [EXISTS]

The 2026-09-16 composition drill received `applied:true` for twenty requests,
but observed only the free-running 60-frame GOP. The engine pushed an upstream
`GstForceKeyUnit` event out of the encoder's sink pad and discarded the boolean
return. This bypassed the encoder entirely. The old test observed the preceding
element's src pad, so it proved the wrong route rather than encoder delivery.

`request_keyframe` now sends the event into the program encoder's src pad and
returns its actual acceptance result. An encoder refusal is `applied:false`.
Passthrough's typed refusal is unchanged. The Rust result remains a boolean;
CeraUI's `packages/cerastream` uses `z.boolean()` instead of the former
`z.literal(true)` so it can parse refusal replies. The
contract field set and wire-schema version do not change. An accepted event is
not a synchronous decoded-IDR acknowledgement:
encoder/firmware failure after acceptance remains observable through the media
path and existing errors, not this boolean.

## Joining after a format change [EXISTS, host graph only]

The RK3588 program encoder requests `header-mode=each-idr` for H.264 and
H.265. A decoder joining at an IDR needs the current SPS and PPS, plus VPS
for H.265. After a format change the parser may have no sets left to repeat,
even with `config-interval=-1`. Keep both settings. Never prepend cached
headers from the old format. This applies to switching and composition,
not to the separate preview encoder.

Verify the output on a board after a genuine format change. A successful
property write does not prove MPP honored the request. Inspect the sets
before each IDR and start a fresh decoder there.

## Evidence for keyframe requests

Before editing production code, an OPi slot-B per-process interposer changed
only the force-event endpoint on the unchanged installed engine and MPP plugin.
Baseline requests reached capture instead of the encoder; the next IDRs arrived
56, 52, 46, 39 and 34 input frames later. Redirecting into encoder src produced
five encoder force-control log entries and five first-following-frame IDRs,
each carrying HEVC VPS/SPS/PPS plus type-19 IDR. Measured output latency was
10.4–35.7 ms. This is a positive control for the installed encoder implementation,
not evidence requiring a plugin keyframe fix.

The strengthened `request_keyframe_sends_force_key_unit` test observes the
encoder src entry, while `request_keyframe_reports_encoder_refusal` exercises
an unhandled event. Both failed before the fix and pass afterwards. Mutating
the acceptance expression to `src.send_event(event) || true` makes the refusal
test fail again. Run:

```sh
cargo test -p cerastream --bin cerastream request_keyframe -- --nocapture
```

The actual cross-built engine candidate, without event redirection, then passed
20/20 requests: every IDR was on the first following input frame, with output
latencies 4.8–35.8 ms. Loader logs identify the candidate executable and plugin.
NAL correlation is scoped to that session's wall-clock start/stop boundaries;
combining later sessions' reset PTS values would produce false frame counts.
The full host suite passed 1,336 tests with eight existing hardware-gated skips;
Clippy, formatting, unwrap audit, native build and ARM64 WebRTC build passed.

No package was installed or released; no slot, kernel driver or plan checkbox
was changed. These focused software checks do not replace the full acceptance
rerun, general RGA mapping census or link timing campaign.
