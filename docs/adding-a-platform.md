# Adding a hardware platform

Platform policy is static data: layers chosen by one `match`. There's no runtime
registration, no dynamic plugin loading and no capability negotiation
(`docs/ARCHITECTURE.md` §8). Adding a board or a chip means adding declarations
and match arms; the compiler points at every arm a new variant needs, so never
bypass it with a `_` arm.

Nothing on this page qualifies a board or a chip. Qualification is a measurement
on real hardware, recorded in `docs/notes/hardware-validation.md`.

## Staged layer model

[EXISTS] The model lives in `crates/cerastream-hal/src/platform/`.

- A **slot** (`slot.rs`) is one picture capability: `Decode(codec)`,
  `Normalize`, `Compose`, `Encode(codec)`, `PreviewEncode` and `NetworkDecode`.
- A **layer** (`layer.rs`) is an immutable `Layer` with an id, a list of
  `(Slot, Decl)` pairs, a list of quirks and an optional default codec. A `Decl`
  (`decl.rs`) either provides a `Provider` (one element, an ordered ladder, a
  detected-decoder hint or autoplug) or forbids the slot with a reason.
- Layers come in four kinds. Chip layers (`layers/rk3588.rs`, `layers/n100.rs`,
  `layers/jetson.rs`) hold what one chip does differently. Accelerator-stack
  layers (`layers/rockchip_mpp.rs`, `layers/intel_qsv.rs`,
  `layers/nvidia_nvmm.rs`) hold what a vendor stack provides. Architecture layers
  (`layers/arm64.rs`, `layers/amd64.rs`) are empty today, because no provider
  depends on the CPU architecture. The generic layer (`layers/generic.rs`) holds
  the portable software providers.
- A **chain** (`chain.rs`) lists the specific layers (chip, then accelerator
  stack), the general layers (architecture, then generic), an optional board
  layer and a `sealed` flag. `chain_for(kind, board)` picks one static chain with
  a single `match`. RK3588 is sealed; N100, Jetson and Generic aren't.
- A **board layer** (`board.rs`, `boards/opi5plus.rs`) carries quirks only. It
  can't declare a provider.

### How a slot resolves

`resolve(chain, slot)` in `resolve.rs` walks the specific layers in order. The
first layer that declares the slot decides it: a provider is selected, and a
`Forbid` stops the walk with that layer's reason. A layer that doesn't mention
the slot passes it on. An unsealed chain then walks the general layers the same
way. A sealed chain never does, so picture capabilities on a sealed chain never
come from a general layer; a slot no specific layer declares is refused with
`sealed: no specific provider`.

Resolution never probes hardware, never reads the board layer and never swaps a
provider after a runtime failure.

The chain's default codec is the first `default_codec` found across the specific
and general layers (`crates/cerastream-hal/src/profiles/mod.rs`).

Quirks are collected separately: `PlatformPlan::quirk` is true when the board
layer or any specific or general layer lists it. Today `rockchip_mpp` lists
`AllocationRouter` and `MppFormatTap`, `rk3588` lists `SnpsHdmirx`, and the
Orange Pi 5 Plus board layer lists none.

### Providers belong to chips, measurements belong to boards

Providers are declared per chip or per accelerator stack, never per board. Two
boards with the same chip get the same elements.

Qualification is separate from selection. `qualification(kind, board, codec)` in
`qualification.rs` returns `Measured` only for a row a board file records; today
that's RK3588 on `BoardId::OrangePi5Plus`. Everything else returns `Untested`.
A provider a chip inherits from its accelerator stack or a general layer reports
`Untested` too, until someone measures it on that hardware and adds the row.

### How the engine uses it

At startup `crates/cerastream/src/run.rs` resolves the chip with
`resolve_hardware_kind` and the board with `resolve_board`, both in
`crates/cerastream/src/engine/hardware.rs`, and builds the engine with
`Engine::with_board`. The engine holds one `PlatformPlan`
(`crates/cerastream-hal/src/platform/plan.rs`, re-exported to the engine by
`crates/cerastream/src/engine/platform_plan.rs`).

Engine code asks the plan its platform questions: `sealed()` for audit gating and
pixel-path reporting, `quirk(..)` for allocation and HDMI-RX routing,
`provider(slot)` for the converter, network decode, compositor and bitrate
property, and `from_specific(slot)` for the encoder preflight skip. It doesn't
compare against `HardwareKind::Rk3588` or `PlatformProfile::Rk3588`;
`crates/cerastream/tests/platform_branch_ratchet.rs` fails if engine assembly
outside `hardware.rs` and `platform_plan.rs` names either one.

Each video codec's parser, media type and wire token come from one table,
`crates/cerastream-core/src/graph/codec.rs`. A platform reuses those identities
and adds none.

## A new board on a known chip

Example: a second RK3588 board.

1. **Board id.** Add a variant to `BoardId` in
   `crates/cerastream-hal/src/platform/board.rs`.
2. **Compatible token.** Teach `board_from_compatible` in the same file to map
   the board's exact device-tree compatible token to the new variant. Match the
   whole token, never a prefix.
3. **Board layer.** Add one file for the board in
   `crates/cerastream-hal/src/platform/boards/`, shaped like `opi5plus.rs`, with a
   `pub static LAYER: BoardLayer` that lists this board's quirks (an empty
   list is fine), and declare the module under `pub mod boards` in
   `crates/cerastream-hal/src/platform/mod.rs`.
4. **Chain arm.** Add a static chain in
   `crates/cerastream-hal/src/platform/chain.rs` that sets `board` and copies the
   chip's chain (`..RK3588`), plus one `chain_for` arm for `(kind, Some(board))`.
   The compiler asks for the RK3588 arm. The N100, Jetson and Generic arms match
   any board with `_`, so a board on one of those chips needs its arm added by
   hand.
5. **Qualification.** `qualification` in
   `crates/cerastream-hal/src/platform/qualification.rs` also needs an arm for
   the new pair. Return `Untested` with the existing reason unless the board has
   been measured. Only a measured board gets a `qualification(codec)` function in
   its board file, with the exact measurement as the reason text.
6. **Tests.** Add the board to `BOARDS` in
   `crates/cerastream-hal/tests/chain_equivalence.rs` and to the board loops in
   `crates/cerastream-hal/tests/qualification.rs` and
   `crates/cerastream/src/engine/tests/platform_plan.rs`.
7. **Hardware smoke.** `tests/hw-smoke.sh` has rows per chip, not per board. Run
   the chip's row on the board and record the result as a row in the matrix of
   `docs/notes/hardware-validation.md`.

No provider changes. If the board seems to need a different element, that's a
chip or stack difference, or a quirk.

## A new chip on a known accelerator stack

Example: another Rockchip chip that uses the MPP and RGA stack.

1. **Variant and token.** Add a variant to `HardwareKind` in
   `crates/cerastream-hal/src/types.rs`, its token to
   `HardwareKind::from_identity` and `HardwareKind::as_str`, and its detection to
   `detect_hardware_kind` in `crates/cerastream/src/engine/hardware.rs`. Detection
   selects RK3588 only when the identity contains `rk3588` (including
   `rk3588s`); other Rockchip chips need their own detection rule.
2. **Chip layer.** Add one file for the chip in
   `crates/cerastream-hal/src/platform/layers/` that lists only how the chip differs from its stack: its own encode and
   preview-encode declarations, a `Forbid` for every slot the stack provides that
   this chip can't, its quirks and its default codec. Declare the module under
   `pub mod layers` in `crates/cerastream-hal/src/platform/mod.rs`. The profile
   helpers expect the chain to declare a default codec and to resolve each
   `Encode` slot, and `PreviewEncode` when present, to one element with a
   bitrate property and an input format.
3. **Chain arm.** Add a static chain in
   `crates/cerastream-hal/src/platform/chain.rs` with the chip layer, then the
   stack layer, then the architecture and generic layers, and one `chain_for`
   arm. Seal it when every picture slot must come from the vendor stack.
4. **Qualification arm.** Add the chip to an `Untested` arm in
   `crates/cerastream-hal/src/platform/qualification.rs`.
5. **HAL profile.** Add one file for the chip in
   `crates/cerastream-hal/src/profiles/` implementing `PlatformProfile` (the existing ones read their encoders, default
   encoder and preview encoder from the chain), and its arm in `profile()` in
   `crates/cerastream-hal/src/profiles/mod.rs`. Its source list lives in
   `crates/cerastream-hal/src/source_kinds.rs`.
6. **Core profile.** Add the matching variant to `PlatformProfile` in
   `crates/cerastream-core/src/graph/spec.rs` (with its `as_str` arm), the
   encoder-table arms in `video_encoder_factory` in the same file and in
   `platform_video_encoder` in
   `crates/cerastream-core/src/graph/templates/encoders.rs`, and the source rows
   in `crates/cerastream-core/src/graph/builder.rs`. That table refuses any pair
   it doesn't list, so a chip with no rows builds nothing. Add device defaults in
   `crates/cerastream-core/src/graph/device_selection.rs` if the chip has fixed
   capture nodes or ALSA cards.
7. **Mapping.** Add the arm to `platform_profile` in
   `crates/cerastream/src/engine/hardware.rs`, and the platform token to the
   parsers in `crates/cerastream/src/dump_pipeline.rs` and
   `crates/cerastream/src/probe_encoder.rs`.
8. **Tests.** Add the chip to `KINDS` in
   `crates/cerastream-hal/tests/chain_equivalence.rs` and to `ALL` in
   `crates/cerastream-hal/tests/profile_conformance.rs` (its exhaustiveness
   witness fails until you do), with per-platform expectations in
   `crates/cerastream-hal/tests/platform_profiles.rs`.
9. **Hardware smoke.** Add the chip's rows to `hal_spec`, `hal_prop_values` and
   `encoder_infeed` in `tests/hw-smoke.sh`, and to its `all` loop. With the
   element absent the script exits 77, never a pass.

A chip on a new accelerator stack also needs a stack layer. That's a larger
change than this page covers.

## Validation

```bash
cargo nextest run -p cerastream-hal       # chains, resolver, profiles, qualification
cargo nextest run -p cerastream --test platform_branch_ratchet
cargo test -p cerastream-core graph::device_selection
cargo clippy --workspace --all-targets -- -D warnings
tests/hw-smoke.sh <platform>              # generic runs here; others exit 77 off their board
bash tests/boot-parity.sh                 # on the board, after cargo build
```

`tests/boot-parity.sh` uses `target/release/cerastream` or
`target/debug/cerastream`, or the binary named by `BOOT_PARITY_BIN`. Its
stream checks need a working stream start, so a dev host isn't proof.

## Checking device strings without a stream

`cerastream dump-pipeline` prints the element list `graph::build` selects for a
platform, source and codec, without starting a stream or probing devices. Use it
to compare a build before and after a change. From a checkout:

```bash
cargo run -q -p cerastream -- dump-pipeline --platform rk3588 --source test_pattern --codec h265 > before.txt
# apply the change, rebuild
cargo run -q -p cerastream -- dump-pipeline --platform rk3588 --source test_pattern --codec h265 > after.txt
diff before.txt after.txt   # empty means the build didn't move
```

On a device the installed binary takes the same arguments
(`cerastream dump-pipeline ...`).

RK3588 capture sources (`hdmi`, `usb_mjpeg`, `libuvc_h264`, `libuvc_h265`) have
no fixed device default, so without a probe they don't build: the command exits
1, prints `does not build` on stderr and writes nothing to stdout. That's true on
the board too, so an empty diff of two failed runs proves nothing. On RK3588 use
`test_pattern`, `rtmp_localhost` or `srt_port_4000`, and check that both files
are non-empty before you diff them.

## Identity detection [EXISTS]

`resolve_hardware_kind` in `crates/cerastream/src/engine/hardware.rs` uses the
`[platform] hardware` config key when it's set and otherwise probes
`/proc/device-tree/compatible`, then `/proc/device-tree/model`, then DMI for
N100. An unreadable or unknown host resolves to `Generic`. An override logs a
startup warning naming the forced token and the detected kind. The board comes
only from an exact compatible token, through `resolve_board`. The resolved kind
and its source are reported in `get-capabilities` as `platform.hardware_kind`
and `platform.source`.

RK3588 detection requires the case-insensitive substring `rk3588` in compatible
or model. This includes `rockchip,rk3588s` (Orange Pi 5) and `rockchip,rk3588`
(ROCK 5B, ROCK 5B+ and Orange Pi 5 Plus). A model such as `Rockchip RK3588 EVB`
also works without compatible. The vendor name `rockchip` alone is insufficient:
RK3576 (ROCK 4D) and RK3568 resolve to `Generic`. These identity matches do not
qualify a board or add a board layer.

## Summary from the former README

HAL profiles and decoder selection now delegate to the
[static layer chain](adding-a-platform.md#staged-layer-model), preserving
their existing results. The engine's board-aware platform plan also supplies
audit gating, allocation/HDMI-RX quirks, synthetic/network normalization, network
decode and compositor availability; the remaining provider migration is incomplete.
Graph assembly, decoder caps and engine codec reports share the elementary-stream
table in `crates/cerastream-core/src/graph/codec.rs`. Forced x264 keeps its H.264
stream identity and its distinct encoder-probe request token.
On RK3588, live preview uses `rgaconvert` and `mpph264enc` even with a saved
Software preference. If the hardware encoder fails preflight, the engine leaves
out the optional preview branch and warns without blocking the program stream.
Encoder selection on other profiles is unchanged. See the
[preview encoder contract](notes/hardware-preview-encode.md#1-the-knob) and
[WebRTC failure handling](notes/webrtc-remote-preview.md#a-preview-source-failure-ends-webrtc-media).
