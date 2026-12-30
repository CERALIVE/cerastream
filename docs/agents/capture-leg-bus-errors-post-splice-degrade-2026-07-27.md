<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## CAPTURE-LEG BUS ERRORS (post-splice degrade, 2026-07-27) [EXISTS]

Todo 35 gave a capture leg two graceful paths: excluded at start when the pre-flight
probe finds no frame, and torn down mid-stream when its device VANISHES from the
hotplug registry. A leg that PASSES pre-flight, is spliced, and THEN fails had
neither, and that gap was hit on the board.

The pre-flight probe realizes a leg's spec into a throwaway pipeline and then
realizes the SAME spec again into the program graph (the deliberate double-open,
mirroring `probe_alsa_open` → `attach_device_audio`). A `v4l2src` can lose the
buffer-allocation race in that re-open window: `journalctl` recorded `Failed to
allocate a buffer … gst_v4l2src_create() … Internal data stream error … streaming
stopped, reason error (-5)` for `/dev/video0` seconds after it was declared playable.

`bus_loop` was the only handler, and it had no idea which leg an error came from and
no access to session state. So the operator got the raw GStreamer string as a generic
`CaptureVideoError` on a stream that was still healthy on its other leg — and, worse,
the leg never entered `Session::degraded_inputs`. That list is what `plan_rejoins`
iterates, and the hotplug teardown was its only writer; **an onboard HDMI-RX never
leaves the registry** (losing cable signal is not a device-vanish event), so nothing
could ever record it. The leg sat in an untracked limbo and every `switch-input` to it
answered `device not found` for ~90 s.

`engine/capture_rebind/bus_error.rs` unifies the two paths. It is a SUBMODULE of
`capture_rebind` on purpose: this is the same reconciliation that tick performs, with
a different trigger. `Session::degrade_capture_leg` is the single writer both share
(teardown + record in `degraded_inputs`); recovery is then the EXISTING rejoin
machinery, unchanged.

- **Switched inputs use the [current open](picture.md).** Retain the
  following name contract for diagnostics, composition and passthrough.
  Every capture-leg element is named
  `capleg:<leg-id>:<n>` (`bus_error::named_capture_leg_spec` — the single seam
  `realize_capture_leg_probed` resolves a spec through, so a leg cannot be probed or
  spliced unattributable). The names ride the `ElementSpec`, applied by
  `encode::make_from_spec` BEFORE the element is parented, because
  `gst_object_set_name` fails on a parented object. A bus message's `src` is walked up
  its ownership chain, so an error against a pad resolves to its element's leg — and
  the leg id in the name makes the raw log line self-describing too.
- **Keep duplicate errors attributable.** A failing leg commonly posts
  a SECOND error (the source's own failure, then its queue's `Internal data stream
  error`), and a concurrent hotplug reconcile can tear the leg down between a message
  being posted and popped. In both cases the leg is already out of `Session::legs`;
  an identity match would miss it and republish the raw error, undoing the calm notice.
- **Fatal vs degradable** mirrors `plan_capture_start`: an unattributable error
  (encoder/mux/transport/audio) surfaces verbatim; an attributable one degrades ONLY
  while another capture leg is still live; the ONLY live capture leg surfaces
  (the only-source contract is unchanged — test-pattern legs never count, so a real
  capture is never silently reduced to colour bars); an already-degraded leg publishes
  nothing. `Surface` means what it always meant — publish and let the supervisor own
  teardown (ADR-0002); no new termination behaviour.
  **Superseded 2026-09-23 for the only-live-leg case in a transcode switching
  session.** That leg no longer surfaces: `plan_capture_loss` answers `Standby`,
  the session switches to the always-built black standby leg, the raw error is
  suppressed, the leg stays rejoinable and no supervisor teardown follows. The
  unattributable and already-degraded rows are unchanged. The decision now lives
  in `capture_resilience/loss_policy.rs` for all three triggers (bus error,
  vanish, HDMI source change); see "…STANDBY, SUSPENSIONS, INTERNAL TRANSITIONS"
  §1 and [`capture-leg-resilience.md` §9](../notes/capture-leg-resilience.md#9-standby--the-last-camera-never-stops-the-picture).
- **Concurrency:** the bus thread now holds an `Arc<Mutex<Inner>>` — the SAME lock the
  run-loop ticks take — so a bus-error degrade and a `capture_rebind_tick` degrade are
  serialized and cannot double-process a leg. The lock covers decision + teardown +
  bookkeeping only; the notice is published after release, matching the ticks' shape.
- **Recovery bound (pre-existing, superseded 2026-09-23):** was governed by
  `REBIND_ATTEMPT_BUDGET` (5 probes per device, reset only on a successful rejoin).
  Those five are now the fast lane of `capture_resilience/recovery_lanes.rs`; the
  slow lane keeps probing for the whole session and resets only on a genuine
  registry add outside the self-release window ("…STANDBY, SUSPENSIONS, INTERNAL
  TRANSITIONS" §2).
- **Operator copy is a CeraUI concern.** CeraUI resolves the toast from the error
  `code` alone, and the calm notice reuses `CaptureVideoError`, so both still render
  the same string. What this fixes engine-side is that the alarming event is no longer
  EMITTED for a degradable leg. Splitting them on screen needs a CeraUI change.

Regression lock (`engine/tests/capture_resilience.rs`): the naming seam always stamps;
the production realize path is attributable from an element AND from a pad; a
post-splice error with a live peer degrades and suppresses the raw string; the
only-source error still surfaces and neither tears down nor degrades the leg; and a
bus-error-degraded leg rejoins through the untouched `capture_rebind_tick` with the
registry never changing. Each link fails red when its half of the fix is removed.

Policy record: [`docs/notes/capture-leg-resilience.md`](../notes/capture-leg-resilience.md) §6.

### Readiness probe close [EXISTS, host tests]

After the 250 ms close guard, Start can wait for the same worker within
the original two-second probe window or the earlier build deadline. Stop
cuts into this wait. Only a confirmed NULL on the probe and all children
frees the camera. Keep the original frame or failure verdict. A missing
observation, panic or unconfirmed close cannot authorize another open.
Live rejoins keep their shorter wait.

On a fresh switching Start, a `negotiation_failed` result for an explicitly
picked libuvc camera with a verified USB attachment permits one more probe.
Check cancellation, ownership and the attachment again. Both probes share
one deadline, capped by the graph build deadline. Check the absolute probe
deadline again in the worker immediately before PLAYING. A queued retry
that expires keeps the negotiation refusal without opening the camera.
Log the Start probe's
GStreamer error and source before classification. Never infer the cause
from the text or substitute another input for a failed pick.

A live resolution or frame rate change gives the libuvc camera it puts on air one
more probe after `no_signal` (`CaptureProbe::OutputEdit`), and after no other result.
It needs a verified USB attachment and a first probe that used its whole
window. The second has a new two-second window, capped by the same graph
build deadline. Any recorded Stop, or the camera's USB unit leaving its
port, ends it. A change's rollback never gets one.

### Live source EOS [EXISTS]

After a fatal read, `GstBaseSrc` can push EOS immediately after posting the
error. The bus worker need not have detached the failed input yet. A selected
`fallbackswitch` pad can forward that EOS to the encoder and mux before the
replacement is selected; changing `active-pad` cannot revive the ended tail.

`engine/capture_eos.rs` contains that event at the live capture boundary. An EOS
without an accompanying camera error takes the same attributed degrade path.
RTMP ingest video EOF selects black standby if that input was active, and the ended
leg is no longer selectable. An SRT input contains its own EOF, is rebuilt, and is
selectable again once its video is back ([note](../notes/rtmp-srt-pull.md)).
ALSA and mixed embedded audio keep their existing silence companions available
without ending the audio encoder. PipeWire carries samples across a separate
pipeline and does not relay capture EOS. Program retirement still drains the
exact graph it owns, before `NULL`; a different graph cannot borrow that drain.
If a source pad already stored a contained EOS, retirement sends that EOS to
the receiving pad on the same link. Replaced or restarted inputs do not replay
the old EOS.

### Live rebind startup order (2026-11-13) [EXISTS]

`realize_rebind_job_result` synchronizes a returned capture chain from its tail
back to its source. A live source can otherwise push before a downstream pad is
active, receive `GST_FLOW_FLUSHING` and pause its task without posting a bus
error. Committing that leg and selecting it then leaves the program frozen.
The pre-flight probe cannot protect this separate activation of the live leg.

`engine/tests/capture_rebind_start.rs`, included by the capture-failover matrix,
requires acknowledgement of the source's first push within two seconds before
accepting an actual buffer at the returned leg's output within the matrix's
unchanged 750 ms bound. A missing acknowledgement fails on the test thread,
including when a delayed push later delivers a buffer. The test then checks
program production, capture status and bus errors. This is synthetic host
coverage, not physical-camera qualification.

### CAPTURE-CAUSE TAXONOMY (schema 0.12.0) [EXISTS]

`LegReadiness` used to carry ONE failure variant, `SignalLess`, so an unplugged
receiver, a converter that could not negotiate the source's real offering, and a
device another process already owned were all reported to the operator as "no
signal". The RK3588 v7.2 converter regression is the middle case, and it surfaced
as `signal-less: /dev/video2` — which sent the investigation to the cable. The
variant is now `Unavailable(cause)`, and the old `SignalLess` maps to **`no_signal`**.

Classification is by the probe's BOUNDED OUTCOME
(`engine/capture.rs::classify_capture_probe_outcome`), never by string-matching a
GStreamer message:

| Probe outcome | Readiness |
|---|---|
| a sample arrived within the bound | `Playable` |
| bus error whose domain is `ResourceError::Busy` (EBUSY) | `device_busy` |
| any other bus error during start, `not-negotiated` included | `negotiation_failed` |
| never reached PLAYING, no bus error | `negotiation_failed` |
| reached PLAYING, no bus error, no sample in the bound | `no_signal` |

The DEGRADE DECISION is untouched — `plan_capture_start` still keys on "playable vs
not", so §1's degrade, §2's only-source `Fatal`, and all five pre-existing
capture-start assertions are byte-identical. Only the payload widened:
`CaptureStartPlan::{Degraded,Fatal}` carry `CaptureCauseEntry { device, cause }`
instead of a bare id.

Pre-flight failures now carry one of `negotiation_failed` / `no_signal` /
`device_busy` through both error surfaces. Runtime notices keep the existing
`capture_video_error` code and add optional `capture_cause`; start rejection keeps
`cerastream.params.invalid` and adds `error.data.capture_causes[]`. The TS client
retains the full data object on `CerastreamRpcError.data` and exposes
`captureCauses()`. This shape is deliberately field-additive: a 0.11.0 Zod object
strips the event field and RPC detail rather than rejecting the envelope. The CI
Rust job regenerates the IPC corpus and fails on a fixture diff, preventing a
serde/Zod change from landing with stale conformance bytes.

Policy record: [`docs/notes/capture-leg-resilience.md`](../notes/capture-leg-resilience.md)
§1 amendment (2026-09-01).

