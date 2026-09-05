# RK3588 preview-tee allocation [PARTIAL]

The allocation-loss investigation remains recorded at
[`c2dd9cc`](https://github.com/CERALIVE/cerastream/blob/c2dd9cc/docs/notes/rk3588-mpp-tee-allocation.md)
on `docs/rk3588-mpp-tee-allocation-note`.

**Phase-7 decision: DEFERRED, keep `preview/mpp_tap.rs` unchanged.** The investigation
records continuing post-tee software conversion (lines 7–12) and the required
post-tee import proof (lines 141–151). It does not establish island preview-tee
DMA-BUF FD/pool identity. Decoder-to-encoder import or successful encoding alone
cannot substitute for that evidence. No new hardware result is claimed here.

See [P7-TEE](../media-island/ledger/phase7.md) for the retirement gate, and the
[generated pipeline catalog](../PIPELINES.md) for builder shapes. The retained
runtime preview splice is separate from those single-source shapes.
