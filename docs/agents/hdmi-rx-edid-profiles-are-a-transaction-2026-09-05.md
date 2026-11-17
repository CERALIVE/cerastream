<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## HDMI-RX EDID PROFILES ARE A TRANSACTION (2026-09-05) [EXISTS — code only, unrun on a board]

A receiver's EDID is what it *advertises*, so rewriting it is how an operator tells
a marginal source to stop offering a mode the cable cannot carry. Two named
profiles are offered — `full` (everything the receiver can take) and
`robust-4k60` (the trimmed, link-margin-friendly list) — through the additive
`hdmirx.setEdidProfile` method.

**The operator picks a POLICY, never a blob.** An EDID is a checksummed 256-byte
structure whose contents belong to the device, so a free-form `edid` field on the
wire could only ever be a way to brick a receiver. The engine owns the bytes;
`writer::profile_blob` is the single place they are spelled.

**Writing it retrains the link, which is why it is a transaction and not a
property write.** Six steps, and the ORDER is the contract:

1. **Refuse while any capture leg is live.** `Engine::capture_active` is a session
   in any non-idle state OR the idle preview leg holding a device — the same union
   `list-devices` uses, because the idle preview opens capture hardware exactly as
   a streaming leg does.
2. **Map the driver's own `-EBUSY` onto the SAME typed refusal.** A parallel kernel
   change makes `VIDIOC_S_EDID` answer `-EBUSY` while the vb2 queue is streaming.
   That is a belt-and-braces net under step 1, and it must be INDISTINGUISHABLE
   from it on the wire: both are `cerastream.params.invalid` prefixed
   `capture-active`, because the operator's remedy is identical either way. A raw
   errno never reaches a caller.
3. **Write, then read back and compare BYTE-FOR-BYTE.** A driver that accepts the
   ioctl and stores something else is the failure this exists to catch.
4. **Persist atomically only after that compare passes** — temp file + `rename` at
   `/data/ceralive/hdmirx.conf`, key `hdmirx.edid_profile`.
5. **Restore the previous profile and persist nothing when it fails.** A persist
   failure ALSO rolls back: hardware and persisted state disagreeing is worse than
   not switching, because the next boot re-asserts the old profile over a receiver
   already carrying the new one.
6. **Re-enumerate the projection only after the link settles.** `settle` polls
   `probe_dv_timings` on the receiver's node until `Locked` (HPD relock) or the
   3 000 ms bound elapses, then reports `relocked` / `no-signal` / `unknown` and
   the caller reads `list_devices_result()`. The pre-switch mode list is stale by
   construction, so it is never what a client receives.

**Two rules a change here must not break.** The hardware write goes through the
`EdidWriter` trait — production is the libc `VIDIOC_S_EDID`/`VIDIOC_G_EDID` leaf,
tests are a fake, and no test may ever open a real node. And the refreshed device
list rides the RESULT, not a `device` event: `DeviceChange` has only
`Added`/`Removed`, an older binding validates that enum as CLOSED, and adding a
member to push a refresh would make such a consumer drop the whole event — the
same closed-enum hazard schema `0.12.0` recorded for `ProcessErrorCode`.

**The persisted document is read FAIL-SOFT.** Absent, oversized (past a 64 KiB
cap), unparseable, or naming an unknown value all degrade to `full`. A device must
boot with a working receiver, not refuse to start over a corrupt state file.

Schema `0.17.0`; bindings package `2026.9.5` had no tag or publish when this was
written. It was published 2026-09-06 from tag `bindings-v2026.9.5`. Board status: the transaction, both refusal mechanisms, the restore
path and the config parser are covered by nine tests against a fake writer
(`engine/tests/hdmirx.rs`) plus a dispatch snapshot pair — but **no real receiver
has executed a profile switch**, and the two blobs in `writer::profile_blob` are
deterministic PLACEHOLDERS, not the real mode advertisements. Swapping in the real
bytes changes that one function and nothing else.

