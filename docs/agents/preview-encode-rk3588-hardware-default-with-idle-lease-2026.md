<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## PREVIEW ENCODE: RK3588 HARDWARE DEFAULT WITH IDLE LEASE (2026-09-04) [EXISTS]

The preview branch's downscaled 640×360 encode defaults to the HAL-published RK3588
`mpph264enc` descriptor for both live and idle preview. Portable profiles still resolve
to software because they publish no hardware capability. Full design:
[`docs/notes/hardware-preview-encode.md`](../notes/hardware-preview-encode.md).

Four facts answer almost every question about this feature.

### 1. The capability is a PLATFORM fact, published by the HAL

`cerastream_hal::preview_encoder_for(kind)` returns an `Option<PreviewEncoderSpec>`
(`crates/cerastream-hal/src/preview_capability.rs`). RK3588 is the only board that
publishes one (`mpph264enc`); every other board and the `generic` profile return
`None` through the trait's default, so on them the feature is structurally absent
rather than conditionally disabled.

The descriptor is COMPLETE on purpose — factory name, scaler factory, codec, the bitrate property
AND its unit AND its scale divisor, the keyframe property and its unit, who repeats
SPS/PPS, the input-caps contract, and the static properties that must be pinned
(`rc-mode=cbr`, `zero-copy-pkt=0`). A bare factory name leaves the consumer guessing
how the bitrate is spelled or scaled. The first-party `mpp*` plugin takes `bitrate`
in **bits per second**, while software encoders use the same property in kbit/s: the
wrong scale is a 1000× error. `engine/preview_encode.rs` is the single site that flattens the
descriptor into the property writes the element actually needs — without that
flattening `PreviewEncode::Hardware` realizes a BARE element that inherits whatever
rate control `gstreamer1.0-rockchip1` happens to default to, and that package is
versioned independently of this engine.

The live splice receives the descriptor's scaler through
`PreviewEncodeResolution` and `PreviewLegSpec.scaler`. RK3588 declares
`rgaconvert` in its profile; software selection retains `videoscale`. The core
splice makes no vendor choice. Standalone idle normalization is unchanged.

`cerastream-core` never sees any of it as platform data; it receives an opaque list
of `(property, value)` pairs. It cannot do otherwise — `cerastream-core` does not
depend on `cerastream-hal` at all, and `cerastream-hal/tests/preview_selection_layout.rs`
fails the build if a generic preview/config/IPC module names a board or a hardware
factory. That scan strips comments but **keeps string literals**, so a realistic
factory name in a `#[cfg(test)]` fixture inside those trees is a violation too; use a
neutral placeholder there.

### 2. Idle preview releases its hardware encoder before stream construction

`preview_encode` reaches the session graph; the idle builder independently prefers
hardware. The idle pipeline owns
the hardware encoder until `SharedPreviewLeg::enter_session` claims session mode,
drives the pipeline to NULL, and receives the bounded release acknowledgement. Only
then may `build_session` open the stream graph. An unacknowledged release fails start
typed `preview-encoder-busy`; `leave_session` reacquires after teardown. This follows
ADR-0007's positive-ack ownership discipline without changing the capability flag.

Because the encoder is fixed when the session graph is built, there is no such thing
as swapping it mid-session. The setting therefore rides the idle-safe
**`reload-config`** and never `change-config` — `change-config` transactionally
REPLACES a live stream, so using it here would restart a broadcast to change a
preview setting — and it applies to the **next stream session**. Operator-facing
helper text must say exactly that. The handler WRITES the config
(`engine/reload.rs`); it does not echo the request, which is why the acceptance test
asks what the next build resolves instead of reading `result.applied`.

### 3. Four outcomes, deliberately distinguished

This table describes the shared resolver. A refused hardware encoder is NEVER
replaced by software: the resolver returns no encoder, so live and idle preview
leave the branch out and report `pipeline-failed`. A bound live RK3588 preview
also uses RGA/MPP for a saved Software preference. The `rk3588-live-preview`
(sealed) or `live-preview` journal warning and the idle `idle preview unavailable`
warning name the refusal. The saved preference and the IPC contract are unchanged.

| # | Situation | Result | Reported |
|---|-----------|--------|----------|
| a | platform publishes no preview capability | software | **nothing** — nothing was refused |
| b | capability published, factory not installed | no preview | `pipeline-failed`; journal `FactoryMissing` |
| c | factory installed, refuses a declared property | no preview | `pipeline-failed`; journal `PropertyFailure { property }` |
| d | built fine, then failed a state transition | existing preview error path | unchanged |

(a) is not a refusal: the toggle is never offered on a board that publishes nothing,
so there was no hardware request to refuse. (c) always names the property — that is
the entire difference between "hardware preview is broken" and "this image's encoder
plugin does not take `rc-mode`". (d) is out of scope by construction; a
post-build state-transition failure surfaces through the preview leg's own error
path, exactly as a software preview failure always has.

The (c) check is a real check at a real seam.
`crates/cerastream-core/src/graph/properties.rs` replaces `realize`'s panicking
`set_property_from_str` with `find_property` + `ParamSpec` deserialization, applies
properties BEFORE `pipeline.add()` so a rejected element never reaches the pipeline,
tears down partial builds, and exposes `preflight_element` for the pre-splice
decision on a throwaway probe. `resolve_preview_encode` takes the descriptor as a
PARAMETER, which is what makes every branch above testable on a dev host with no
Rockchip board.

### 4. The IPC triple: capability, realized, requested — three different places

Schema version is UNCHANGED; every field is additive-optional, so legacy bytes still
decode.

| Fact | Where it lives | Shape |
|------|----------------|-------|
| **capability** — can this board do it at all | `get-capabilities` → `preview.preview_hw_capability` (`messages/capabilities.rs`) | `Option<bool>`. Idle-safe, stamped from the HAL descriptor at request time; true whether or not a session exists |
| **realized** — what the LIVE graph actually built | `status` → `preview_encoder_realized` (`events/preview_realized.rs`) | `{selected_element?, realized_element, mode, fallback_reason?}`. Session-scoped; absent when no preview branch is spliced |
| **requested** — what the operator asked for | `reload-config.preview_encode` (an INPUT) plus CeraUI's own persisted config | `"software" \| "hardware"`. There is **no** requested field on any report — do not go looking for one |

`preview_encoder_realized` is a sibling of `active_encode`, not nested inside it:
preview and egress are different graph branches and are independently absent. Read
`selected_element` and `realized_element` as a PAIR — that pairing IS the
informational content:

| selected | realized | mode | `fallback_reason` | Means |
|---|---|---|---|---|
| absent | `x264enc` | software | absent | board publishes no preview encoder |
| `<hw>` | `x264enc` | software | absent | operator CHOSE software on a capable board |
| `<hw>` | `<hw>` | hardware | absent | hardware delivered; a saved Software request can also produce this on RK3588 |
| `<hw>` | `x264enc` | software | `factory-missing` | OLDER engines only: plugin not in this image |
| `<hw>` | `x264enc` | software | `property-failure` + `property` | OLDER engines only: plugin rejected a declared property |

Current engines never emit the last two rows: a refused hardware encoder leaves
the preview out, so the field is absent and the preview reports `pipeline-failed`.

**The rule that outranks all of the above:** absent ≠ `"software"` ≠
`preview_hw_capability: false` ≠ `preview_hw_capability` absent. Four readings, four
meanings — unknown because no branch is spliced or the emitter is legacy / a branch
that IS encoding in software / a board that publishes no preview encoder / a legacy
engine that never stated a capability. Defaulting any one of them into another either
hides a working toggle or offers one the board cannot honour. Pinned on both sides by
the same-named test in Rust and in the TS parity suite
(`absent_is_not_software_and_software_is_not_missing_capability`).
`preview_hw_capability === true` says hardware is declared, not that both modes
are permitted or that hardware preflight passed.

The wire and config vocabularies are two enums because `cerastream-ipc` does not
depend on `cerastream-core`; `config_mode_from_wire` / `wire_mode_from_config` in
`engine/preview_encode.rs` are the ONLY crossing point, pinned by
`the_wire_and_config_vocabularies_stay_in_lockstep` (same pattern as
`PLATFORM_HARDWARE_TOKENS`).

### Unvalidated on hardware — which is why it ships off

Every branch above is proven on a dev host with synthetic descriptors driven against
real GStreamer factories, which covers the selection logic, the property contract,
and the whole taxonomy. It does NOT cover whether RK3588's `mpph264enc` sustains a
concurrent second session alongside the program encode, what that costs, or what it
does to preview latency. Treat `preview_encode = "hardware"` as unvalidated on a
board until that drill runs — [`docs/notes/hardware-validation.md`](../notes/hardware-validation.md).

A related but different question — whether the RK3588 encoder should use both VEPU
cores for ONE session — is answered separately and negatively for now: see the
`h265:auto_tile` row in "WHERE TO LOOK" and
[`docs/notes/dual-core-encode.md`](../notes/dual-core-encode.md).

