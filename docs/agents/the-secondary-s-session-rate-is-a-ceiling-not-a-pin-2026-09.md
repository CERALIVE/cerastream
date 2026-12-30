<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## THE SECONDARY'S SESSION RATE IS A CEILING, NOT A PIN (2026-09-22) [EXISTS — board-verified on an Orange Pi 5+]

A 4K59.94 composition never opened its secondary. An HDMI primary at
`3840x2160@60000/1001` plus a real Logitech BRIO reported
`capture_cause: negotiation_failed` on `/dev/video1` on every run and at every
geometry, while 30 fps sessions composed both legs fine. Two earlier passes
mis-located it — the first blamed the BRIO's raw-family 30 fps ceiling, the
second wrote an open framerate RANGE onto the secondary's OUTPUT capsfilter
(`cerastream#204`) and reproduced the failure byte-identically on real silicon.

**The refusal is at the SOURCE, upstream of everything either of those touched.**
`resolve_input_kind` builds the secondary's `InputKind` from the SESSION
overrides, so `SourceSpec::build` emits a capsfilter directly downstream of
`v4l2src` demanding `image/jpeg,width=3840,height=2160,framerate=60000/1001`.
Read off the live engine with `GST_DEBUG=2,v4l2:5`, the probe's own element
answers:

```
<v4l2src2:src> probed caps: … image/jpeg, width={ 4096, 3840 }, height=2160,
    framerate={ 30/1, 24/1, 20/1, 15/1, 10/1, 15/2, 5/1 }
<v4l2src2> error: streaming stopped, reason not-negotiated (-4)
```

The BRIO advertises **no `60000/1001` at any geometry** — `v4l2-ctl` finds zero
59.94 intervals on the whole device — and it refuses 0.17 s into the probe, not
at the 2 s bound. `videorate` sits AFTER that capsfilter and never gets to absorb
anything, which is why an open output range could not help: the constraint it
removed was never the binding one.

`capture::source_mode::resolve_source_mode` makes the session rate and resolution
**ceilings** for that leg: the highest advertised rate at a chosen geometry and
the highest advertised geometry no larger than the session's. A
camera advertising the session rate keeps byte-identical caps. If no preset
fits, the inset uses the [backup mode rules](../notes/source-mode-ceiling.md)
at each open. A camera with only larger or faster modes can use more
capture bandwidth. This fallback has host tests only.

This pure classifier has five verdicts: `Native`, `Retimed`, `Rescaled`,
`RetimedRescaled`, and `Unusable`. In the original Start case only the
secondary used both selected axes. With [live program output](capability-contract.md#live-program-output),
the primary can also use its own capture mode. The compositor output stays
pinned. A width-list caps structure (the BRIO's `{4096,3840}`) has no
scalar width in `CapsEntry`, but retains its known height and frame-rate list;
the classifier keeps the session geometry at that height and judges its rate
device-wide. A genuinely 1080p-max ladder instead selects 1080p under a 2160p
session. Missing/unusable media-family evidence keeps the original session
values so the existing negotiation failure remains visible. Host-only tests
cover the mode matrix; this extension has no new board receipt. See
[`docs/notes/source-mode-ceiling.md`](../notes/source-mode-ceiling.md).

**The cached ladder is judged device-wide when it cannot spell the geometry, and
that is load-bearing.** `CapsEntry` holds ONE width, so a v4l2 structure
advertising a LIST contributes no entry at that geometry at all — the BRIO's
`width={4096,3840} height=2160` MJPEG modes are entirely absent from
`list-devices`, whose only 3840-wide row belongs to the HDMI-RX. A
geometry-scoped-only search therefore fell straight back to the session rate and
changed NOTHING on hardware; that was the first patched build's measured result.
Do not "tighten" it back.

Board record, same OPi and the same real BRIO+HDMI pairing: production
`b788e176` reproduced the failure twice (`SECONDARY_VIDEO1_OPEN=0`, one
`negotiation_failed`), the patched build opened both legs
(`SECONDARY_VIDEO1_OPEN=2`, zero errors, egress ffprobe-verified `hevc
3840x2160 @ 60000/1001`) with the secondary logging `Set capture framerate to
30/1`, and both 1080p30 and 2160p30 regression arms still opened both legs with
zero errors. What it does NOT claim: no visual confirmation of the PiP inset was
made, and nothing here generalizes past this camera — a secondary with a
different ladder sits at a different threshold.

That board check left the primary caps and compositor output fixed. Letting either
float is the recorded VEPU580 hang; see "THE COMPOSITOR'S OUTPUT IS PINNED".

