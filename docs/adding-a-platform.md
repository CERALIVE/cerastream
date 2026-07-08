# Adding a hardware platform

The HAL is deliberately boring: **trait objects + one `match`** (guardrail,
`docs/ARCHITECTURE.md` §8 — no registry, no dynamic plugin loading, no
capability negotiation). Adding a SoC is one new file plus two match arms; the
conformance harness validates the new profile automatically.

Worked example: the N100 profile (`crates/cerastream-hal/src/profiles/n100.rs`)
is the smallest complete reference — hardware encoder, kbps unit, 1080p cap.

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
cargo clippy --all-targets -- -D warnings
tests/hw-smoke.sh <soc>               # on the board (exit 77 elsewhere)
bash tests/boot-parity.sh             # on the board, full 6-check gate
```

## Follow-on (not yet implemented)

Identity auto-detection: `boot-parity.sh`'s `board_present()` already probes
`/proc/device-tree/compatible` (RK3588). The older Jetson probe is DEFERRED — not
currently planned for launch hardware.
Deriving `HardwareKind` from the same probes — instead of requiring the
identity string in config — is a candidate improvement; keep it as a thin
`HardwareKind::detect() -> Option<HardwareKind>` that config can override, and
preserve the typed `UnknownPlatform` error for the no-match case.
