<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## A STREAM LAUNCH RESERVES ITS ALSA CARD (2026-07-30) [EXISTS, as the ADR-0007 §14 barrier]

The ADR-0007 handoff released the idle sidecar before the program graph opened the
device, synchronously and fail-closed — and starts still failed
`audio-device-unavailable: ALSA capture device 'hw:CARD=DJIPocket3' is busy or
unavailable` on the board (0/5 and 2/5 clean). Releasing a card orders the release,
not the window after it: the §10/§11 selection layer reconciles every engine tick
with no idea a start is in flight, so the meter could take the card straight back
while the program's ALSA pre-flight was still opening it.

`AudioMeter` now RESERVES the card a launch will open (`engine/lifecycle.rs`
resolves it from the same `resolve_audio_plan` the builder uses, so the reserved and
probed cards cannot diverge). A reserved card is not a candidate, is never opened by
`build_live`, and is not re-entered by the parked-host recovery. Two non-obvious
parts: the lease's 3 s `Acquiring` timeout is suppressed while the reservation
stands — its action is `ReopenSidecar`, and every real board start runs past 3 s, so
the timer was itself the re-acquirer — and the reservation carries a 30 s expiry as
the liveness backstop for a caller that dies mid-launch. The FSM is unchanged; this
is a rule in the layer above it. See ADR-0007 §5.2.

**Amended 2026-11-24 (ADR-0007 §14).** The claim no longer names one card. A mix names
its primary input by registry id and opens others, a network program names none, and a
running program reopens a card that came back, so one reserved card left the rest free
for the meter to open mid-session. `engine/audio_meter/barrier.rs` now bars every
capture that cannot share its card, targets and single preference alike, from the
launch until `stream_released`, a refused start or a failed launch, with the same 30 s
backstops. Both the launch row and the backend are the program's own, fixed before the
meter is told, so a later backend change does not move the barrier. `stream_released` is
a verified release only from retirement: an ordinary stop calls it whether or not the
pipeline reached NULL.

Under a PipeWire program the barrier is up as well, and it bars ALSA-backend captures
only: an ALSA target (HDMI-IN with no node) is released before the program opens its
cards and opens again only once the engine reports the program gone. A PipeWire capture
is left alone there, because PipeWire multiplexes the device: it gets no release handoff,
`confirm_stream` selects the program-tail meter logically while the sidecar continues
polling, and stop clears that selection without a reacquire. A genuine device removal
still closes and parks the sidecar; only stream-lifecycle exclusivity is retired.
ADR-0010 §1.1 classifies every ADR-0007 rule on the two arms.

