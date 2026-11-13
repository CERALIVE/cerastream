# Adding a hardware platform

The HAL is deliberately boring: **trait objects + one `match`** (guardrail,
`docs/ARCHITECTURE.md` §8 — no registry, no dynamic plugin loading, no
capability negotiation). Adding a SoC is one new file plus two match arms; the
conformance harness validates the new profile automatically.

Worked example: the N100 profile (`crates/cerastream-hal/src/profiles/n100.rs`)
is the smallest complete reference — hardware encoder, kbps unit, 1080p cap.

## Staged layer model

[PARTIAL] `crates/cerastream-hal/src/platform/` declares static chip, accelerator,
CPU architecture and generic layers. The four production profiles resolve encoder
specs, defaults, capture converter factories and optional preview encoders through
this chain. Decoder hints come from its Decode slots, and sealed chains require
their declared decoder instead of ranking other detected candidates. Public
profile signatures, capture memory contracts and preview contracts are unchanged.
The engine keeps one board-aware `PlatformPlan`, exposed through
`crates/cerastream/src/engine/platform_plan.rs`. Startup resolves the exact board
compatible token separately from chip detection. Audit gating reads the plan's
sealed policy; allocation routing and HDMI-RX routing read its quirks. Capture
rebuilds retain the board plan, and idle preview uses the same audit policy.
Synthetic and network video branches read the Normalize provider's factory and
scaler requirement. NetworkDecode selects an explicit demuxer and declared
decoders using the session's platform, or the existing decodebin autoplug path.
Composition readiness, request admission and capability reporting require a
Compose provider, retaining the same READY trial and typed refusal causes.
The composition tail still builds `rgacompositor` directly. Encoder preflight
skips general-layer encoders and forced x264; runtime bitrate properties read the
selected Encode provider, with forced x264 using generic H.264. Pixel-path
reporting reads the plan's sealed policy. The engine's default codec remains
unchanged and is checked against every platform chain's declared default.

[EXISTS] `crates/cerastream-core/src/graph/codec.rs` owns each video codec's parser
factory, GStreamer media type and wire token through `VideoCodec::info()`.
Encoder templates, passthrough assembly, GOP probes, declared network decode,
capture reports and decoder sink caps consume that table. Platform additions
reuse these identities; parser properties remain owned by their graph sites.
Forced x264 produces the H.264 stream identity, while its encoder-probe CLI still
uses the distinct `x264` request token.

The optional `PreviewEncoderSpec` includes `scaler` alongside its encoder
contract. The RK3588 profile supplies `rgaconvert`. The engine's
`crates/cerastream/src/engine/preview_encode.rs` carries that value into core's
`PreviewLegSpec.scaler`, so `crates/cerastream-core/src/preview/leg.rs` builds the
named scaler without choosing a vendor. Software selection and software fallback
keep `videoscale`. The standalone idle-preview normalization is unchanged.

`PlatformPlan` is public in the HAL library; engine assembly now consumes its
slot API without unused binary methods or lint suppression.
`provider` returns the selected provider or the resolver's typed `Resolution`
refusal; an engine consumer owns conversion to `EngineError`. `from_specific`
reports whether the first declaration in the specific chain provides the slot,
stopping at a refusal. `from_chain` accepts a static policy for isolated checks;
it neither registers providers nor probes hardware.

`chain_for` selects one immutable chain by hardware kind and optional board id.
`resolve` walks its specific layers first: a provider selects, a refusal stops,
and an absent slot continues. An unsealed chain then visits the general layers.
RK3588 is sealed, so its picture providers never come from a general layer.
Selection does no probing and never replaces a provider after a runtime failure.
Board layers never participate in provider resolution. The Orange Pi 5 Plus
layer declares no quirks; its board module holds the historical per-codec 4K60
measurement. `platform::qualification(kind, board, codec)` returns that measurement
only for RK3588 with `BoardId::OrangePi5Plus`, and returns `Untested` with the
existing reason for every other combination. The engine maps this verdict to
the unchanged capability wire report after parsing the probed compatible token
with `board_from_compatible`. Architecture layers are empty because today's
provider data has no CPU-specific differences.
The Rockchip MPP layer declares `AllocationRouter` and `MppFormatTap`; the RK3588
chip layer declares `SnpsHdmirx`. Quirks are collected from the board and all
specific and general layers, independently of provider resolution.

`cargo nextest run -p cerastream-hal` checks every slot against today's profiles
and decoder hints, with and without a board, and exercises inheritance, explicit
refusals, sealing and board independence. This adds no hardware qualification.

## The seven steps

1. **Variant** — add the SoC to `HardwareKind` in
   `crates/cerastream-hal/src/types.rs`. The compiler now errors on every match
   that must learn about it (this is the extension mechanism — do not bypass it
   with a `_` arm).

2. **Identity parse** — add the canonical identity string (lowercase, e.g.
   `"rk3588"`) to `HardwareKind::from_identity` in `types.rs`. Unknown strings
   must keep returning `UnknownPlatform` — never a silent generic fallback.

3. **Profile file** — create `crates/cerastream-hal/src/profiles/<soc>.rs`: a
   zero-sized struct implementing `PlatformProfile` (8 methods). Source the
   encoder elements, bitrate unit (`venc_bps` = bits/s for `nvv4l2*`/`mpp*`
   class encoders, `venc_kbps` = kbit/s for `qsv*`/`x26x`), static properties,
   convert chain, source caps, and capabilities from the vendor's GStreamer
   stack — and from a real captured pipeline, not guesswork.

4. **Selector** — add the `mod`/`pub use` in `profiles/mod.rs` and the match
   arm in `profile()`. (Steps 1 and 2 already made the compiler demand this.)

4a. **Capture-device defaults** — if the platform has fixed capture nodes or
   ALSA cards, add its rows to `device_defaults()` in
   `crates/cerastream-core/src/graph/device_selection.rs`. That function is the
   SINGLE SITE for every device node / ALSA card the templates emit — the
   pipeline templates carry NO device literals; they read the resolved string
   from `Ctx`. Selection precedence is **operator override → probe → this
   default**: at build time `graph::build` (`probe: None`) uses the default here,
   and `graph::build_probed(…, Some(&[ProbedDevice]))` resolves the real device
   by STABLE IDENTITY — the HDMI-RX kernel-driver marker for a raw HDMI leg, and
   the ALSA `card id` → `hw:CARD=<id>` for USB audio (never a reorder-fragile
   `hw:<index>`). A probe that finds no matching device surfaces a typed
   `DeviceSelectionError` (mapped to the wire `cerastream.device.not_found` /
   `cerastream.audio.device_not_found` codes) — never a silent fall back to the
   default. Cover the new rows with `device_selection` unit tests: the frozen
   default, a probe-resolved device, and a missing-device typed error.

5. **Fixtures + expectation tests** — add representative golden pipeline
   fixtures under `tests/fixtures/pipelines/` and per-platform expectation
   tests in `crates/cerastream-hal/tests/platform_profiles.rs` (exact element
   names + the load-bearing static properties). The cross-platform invariants
   (round-trips, unit/name consistency, duplicate properties, default-codec
   sanity) come for free once the platform is in the `ALL` table of
   `tests/profile_conformance.rs` — extend that table; the exhaustiveness
   witness fails until you do.

6. **Hardware smoke row** — add the platform to `tests/hw-smoke.sh`: a
   `board_present()` probe (e.g. a device-tree compatible string) plus the real
   encode check. Board absent must `exit 77` (skip), never false-pass. Document
   the board in `docs/notes/hardware-validation.md`.

7. **Boot parity** — add a hardware-gated profile row to
   `tests/boot-parity.sh` and the matrix in `docs/notes/hardware-validation.md`.
   The profile ships only after the gate passes on the real board.

## Validation

```bash
cargo test -p cerastream-hal          # conformance + expectations + corpus scan
cargo test -p cerastream-core graph::device_selection   # device defaults + probe resolution
cargo clippy --all-targets -- -D warnings
tests/hw-smoke.sh <soc>               # on the board (exit 77 elsewhere)
bash tests/boot-parity.sh             # on the board, full 6-check gate
```

## Verifying selected device strings (no stream needed)

`cerastream dump-pipeline` echoes the SELECTED launch string for a
`(platform, source, codec)` build without starting a stream — the byte-stable
`graph::render_launch_string` output of `graph::build` (default profile). Use it
to confirm a platform's device defaults, or as the board byte-comparison when a
selection-mechanism change must leave the device strings unchanged:

```bash
# On the board, before and after the change — the diff must be empty.
cerastream dump-pipeline --platform rk3588 --source hdmi --codec h265 > before.txt
# … apply change, rebuild …
cerastream dump-pipeline --platform rk3588 --source hdmi --codec h265 > after.txt
diff before.txt after.txt   # zero difference = device defaults frozen
```

## Identity auto-detection (implemented)

Deriving `HardwareKind` from the boot probes — instead of requiring the identity
string in config — is live (PR #38). `resolve_hardware_kind()` in
`crates/cerastream/src/engine.rs` probes `/proc/device-tree/compatible` first (the
reliable SoC marker, the same probe `boot-parity.sh`'s `board_present()` uses),
then `/proc/device-tree/model`, then DMI for N100, and fails safe to `Generic` on
an unreadable or unknown host. An explicit `[platform] hardware` config key
overrides the probes; when it is set the engine logs a startup warning naming both
the forced token and the auto-detected kind, and the typed `UnknownPlatform` error
is preserved for a token that names no known platform. The resolved kind and its
source (`detected` vs `override`) are exposed over IPC in `get-capabilities`
(`platform.hardware_kind` / `platform.source`). The Jetson probe is DEFERRED — not
currently planned for launch hardware.
