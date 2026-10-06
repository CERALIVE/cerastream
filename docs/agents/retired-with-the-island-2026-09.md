<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## RETIRED WITH THE ISLAND (2026-09)

- **Keep one binary valid across the RGA handover by falling back to the exact
  V4L2 RGA2 driver/card identity.** Retired on P7-CONVERTER: the first-party
  `rgaconvert` READY trial is now the only converter admission path.
- **Pin the legacy RK3588 node/card defaults in characterization builds.**
  Retired on P7-DEVICES: fixtures pass those historical identities explicitly;
  production capture requires overrides or a stable-identity probe.
- **Retain high-frame-rate decoder split caps, forced format and injected decoder
  dimensions; retain SRT autodecode.** Retired on P7-SHAPES: caps and declared MPP
  decoders replace those compatibility branches.

Rows: [`phase7.md`](../media-island/ledger/phase7.md). The preview pool tap and
all three encoder-preflight anti-patterns below are **not retired**: P7-TEE and
P7-PREFLIGHT are both DEFERRED, with the missing evidence named in the ledger.

