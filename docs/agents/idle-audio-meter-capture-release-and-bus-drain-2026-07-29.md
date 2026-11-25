<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## IDLE AUDIO METER CAPTURE RELEASE AND BUS DRAIN (2026-07-29) [EXISTS — BOTH ARMS]

The idle meter had two independent GStreamer failure modes. On `DeviceRemoved`,
`LeaseAction::ParkUnavailable` emitted `unavailable` but did not close the sidecar,
leaving `alsasrc` PLAYING on a deleted ALSA node and pinning the capture fd for the
life of the process. `AudioMeterHost::release_parked_handle` now closes that handle;
`MeterSidecarPipeline::open` also forces a full NULL→PLAYING cycle, because re-asserting
PLAYING on an already-PLAYING pipeline is a successful no-op and does not open a
re-enumerated node. The bounded release remains fail-closed. See
`crates/cerastream-core/src/preview/audio_meter.rs` and `meter_sidecar.rs`.

The same sidecar then exposed a non-obvious GStreamer footgun: `GstBus::pop_filtered`
is destructive for every message it walks past, not only the matching message it
returns. The device-error poll drained the shared bus with an `Error` filter before
the level poll could read it, silently consuming queued `level` messages and making a
healthy card look untriggered. The sidecar now performs exactly one unfiltered drain
per poll and classifies it into `BusDrain { errored, level }`; reopen flushes both so
stale messages from the dead handle cannot revive it. Any future sidecar bus consumer
must use that shared drain rather than adding a second filtered pop. This is the
`419c9d4` handle-release fix plus the `cb60027` bus-drain correction.

**Backend scoping: both of these survive on the PipeWire arm.** They are
signal-truth rules, not exclusivity ones (ADR-0010 §1.1 classifies §5.1 that way).
PipeWire retires the stream-lifecycle handoff, NOT the honest close/park/recovery on
a genuine device loss. Its recovery must rebuild the sidecar from the fresh registry
node: a NULL→PLAYING cycle on the old `pipewiresrc` leaves its proxy tied to the
vanished node (board-proven by physical DJI power-cycle; service rebuild restored it).
The live sidecar records its resolved capture target so a serial-only early add followed
by a silent registry refresh to the final `node.name` replaces the proxy even though the
persisted card selection did not change. An opened-but-silent PipeWire target gets one
fresh-proxy retry after the two-second delivery window before ordinary demotion, covering
the provider-add-before-capture-ready race without pinning a genuinely dead node. ALSA
keeps its same-pipeline reopen. A destructive filtered bus read is no safer just
because the daemon shares the device. Only the handoff arms below are no-ops, and only for
a PipeWire capture under a PipeWire program: an ALSA-backend target is barred and released
there too (ADR-0007 §14).

