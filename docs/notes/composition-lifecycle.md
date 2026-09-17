# Composition lifecycle repair [PARTIAL — candidate verified, unreleased]

## Failure paths

The released `2026.9.4` engine could not represent a composition clear in
`change-config`: `Option<CompositionConfig>` collapsed JSON null into omission,
`is_empty` rejected it, and `merge_delta` retained the existing mode. The binding
also rejected null. The correction preserves absent/null/object independently.
Only object updates may take the live layout/rebind shortcut. Null enters the
existing teardown/rebuild/outcome-gate transaction and retains its rollback.

Once that transition executed on hardware, the switching graph exposed a second
fault. The HDMI leg's allocation request before `videorate` carries 60000/1001,
while the output contract carries 30/1. The router's complete caps-subset check
refused that request despite identical NV12 geometry. `rgaconvert` then refused
system-memory output. Composition was unaffected because its compositor owns
its output pool. A live trace proved the query probe ran and the 30/1 control
received a valid proposal; this was not a PUSH/PULL probe-direction defect.

Allocation compatibility now excludes only cadence from the subset comparison.
The original request caps still reach the encoder, the returned pool still names
those exact caps, and positive rate, pixel format, geometry, memory features,
allocator, alignment, size and topology checks remain enforced. No software
conversion or CPU-copy override is introduced.

## Regression evidence

- IPC null-vs-omission round trip: assertion-RED before the serde correction.
- Delta merge and real transaction runner: RED before, GREEN after; reverting
  clear handling reddens both tests while existing object-update controls pass.
- Published Zod schema: RED before, GREEN after, RED when nullable is removed.
  The Rust-generated conformance fixture carries null alongside geometry.
- Real `videorate` allocation query at 60000/1001 into a 30/1 contract: RED
  before, GREEN after, RED when exact cadence matching is restored. Existing
  same-rate, incompatible-layout, pool/allocator and lifetime controls remain.

## Hardware receipt — 2026-09-17

OPi only. Per-process candidates, no package installation or slot changes.
Baseline was released librga R1 `1.10.5+ceralive.1`, plugin
`1.14.4+ceralive.6`, engine `2026.9.4` and installed CeraUI
`2026.9.1-20260906T194131.f3c52d5`. Both original lifecycle failures were
reproduced before editing. Final candidate identities:

| Component | SHA-256 |
|---|---|
| Engine, this correction over `d3af5f4` | `a00566a5c10a51ce03f56d6f8cc8e483307da00c28dbc0dd837fe4d33b4a0a5c` |
| CeraUI lifecycle candidate | `95fb43788c9a04364e67510db0eba24cc876d8b743341dba4c9390624f80f0ff` |
| Released librga R1 | `07b6b6c466c6bddbcf7006e5b678d68de372b44686e6eb8ea3fcf00ce1cb6b74` |
| Released RGA plugin | `11953a7342f316c3200d0fcc7106c9b15bf7b2102d06c0e72dd1d3ccab9458cc` |
| Released MPP plugin | `591aa2d637c7b95a2f22c93dfd755b3b06964e7ef9ab01083753d5f90237799b` |

Kernel `7.2.0-ceralive-rk3588`, libmpp `1.5.0-1`; HDMI input NV16
3840×2160 at 60000/1001, output HEVC 1920×1080 at configured 30/1, no audio.
No new rate or sustained-duration qualification is claimed.

- Live disable at 07:06:07.646 UTC completed `applied` at 07:06:09.645.
  Independently decoded images show the inset before and none after. The new
  session reports both capture legs plus synthetic `a` and `b`. An ordinary
  switching start independently provides the positive roster control.
- SIGKILL at 07:10:28 restarted systemd (`NRestarts` 0→1). CeraUI's one-shot
  restoration completed at 07:10:40.230, with runner elapsed 11.590 seconds,
  a populated switching roster and primary-only decoded media. A subsequent
  operator start succeeded at 07:12:40.508. These require the companion
  CeraUI stop-completion, reconciliation and snapshot fixes; engine-only
  deployment does not fix the original stuck control-plane state.

The first candidate failed and rolled back because it lacked the cadence fix;
that receipt is retained, not relabelled. A stale earlier recovery-error band
survived successful restoration; its CeraUI retraction fix was host-tested after
this binary's hardware run. Raw private bundle: **opi-lifecycle-20260917**.
Installed hashes/config/state were restored; B booted/good, A good, budgets
3/3. No counters were cleared. No release, pin or plan-checkbox changes.
