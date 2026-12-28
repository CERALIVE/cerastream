<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## DOCS DISCIPLINE (Rule A)

**Keyframe event routing [EXISTS].**
Engine `2026.9.4` combines this fix (#169) with the canonical libuvcsrc
dependency (#168). Bindings `2026.9.7` correct `applied` to a boolean; the older
`2026.9.6` validator rejects `false`. Merge producer changes before consumer upgrades.

`request-keyframe` must send the upstream
force-key-unit event **into the encoder src pad**. Pushing it from the encoder
sink skips the encoder and sends it toward capture instead. Return the actual
event acceptance boolean, never an unconditional `applied:true`. The result is
event acceptance, not a synchronous assertion about encoded NALs. The host tests
observe the encoder-entry boundary and refusal; OPi endpoint-toggle evidence and
proof limits are in [`docs/notes/keyframe-routing.md`](../notes/keyframe-routing.md).

For every behavior or structure change, update the affected authoritative docs
in the same PR. Review [AGENTS.md](../../AGENTS.md#where-to-look) and [README.md](../../README.md#documentation).
Edit only affected claims, routes or instructions. Keep affected ADRs and
[architecture](../ARCHITECTURE.md) current as the canonical decision record.

# UVC canonical naming

`gstlibuvcsrc` supplies portable H.264/H.265 capture through canonical `libuvcsrc`.
Existing engine factory `libuvch264src` remains a supported alias (as does
`libuvch26xsrc`). This package/docs rename does not change discovery, graph
factories, admission allowlists or persisted IDs. The release package depends on
`gstreamer1.0-libuvcsrc`; publish that provider before releasing this change.
See [`docs/notes/uvc-h264.md`](../notes/uvc-h264.md) for the no-generic-fallback
contract and the distinction between portable capture and RK3588 silicon.
