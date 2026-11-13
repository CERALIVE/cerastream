# 4K60 qualification — item 28 evidence promoted by item 33

Status: [PARTIAL] — two measured OPi media rows, not fleet qualification.

## Capability scope

`get-capabilities.encoders[].gates."4k60"` is `measured` for H.264 and H.265
only on RK3588 with the exact Orange Pi 5 Plus device-tree compatible. The
existing read-only hardware-identity probe supplies that value. The HAL's
`platform::qualification` selects the historical row in `platform/boards/opi5plus.rs`;
the engine projects its verdict and reason onto the existing wire fields. A missing,
unreadable or unknown identity, Rock 5B+, and every other platform retain
`untested`. No config override can manufacture board identity.

This is a historical qualification record, not a runtime benchmark or installed
stack attestation. The reason names the tested source, format and rate. The
existing `max_framerate=60` ceiling is unchanged; **60000/1001 was measured,
not 60/1**. Other sources, modes, bit depths, composition and other boards gain
no qualification. The engine's encoder preflight and start/degrade gates are
unchanged. No IPC field, schema version, binding version or release changes.

The engine golden is `crates/cerastream/tests/fixtures/opi-4k60-encoders.json`.
Tests exercise the actual capability projection with injected identities,
including Rock, absent identity, near-match board strings and platform overrides.

## Accepted recordings

Sony FX30 → `snps_hdmirx`, 3840×2160p59.94 on the OPi production kernel.
The owner-selected deep-colour signal was reduced to 8-bit NV16 by capture,
then normalized to NV12. This is **not** HDMI precision preservation or Main10.

| Result | H.265 | H.264 |
|---|---|---|
| Encoded profile | Main, 8-bit | High, 8-bit |
| Recorded bytes | 913,720,608 | 875,926,968 |
| Independent full software decode | exit 0 | exit 0 |
| Decoded frames / duration | 111,489 / 31:00.008150 | 111,489 / 31:00.008150 |
| Active intervals / median fps | 1,850 / 59.940060 | 1,850 / 59.940060 |
| Active stale intervals | 0 | 0 |
| Converter fallback / dropped / layout-rejections | 0 / 0 / 0 | 0 / 0 / 0 |
| Original harness | TIMEOUT, exit 124 | TIMEOUT, exit 124 |

Both full video timelines are continuous: 55,745 adjacent 1501-tick intervals
and 55,743 adjacent 1502-tick intervals at 90 kHz. Identical totals are expected
from `-t 1860` at `60000/1001`, not evidence reuse: 1,724 H.264 sample signatures
are absent from the H.265 progress. Distinct retained SHA-256 identities:

| Artifact | H.265 | H.264 |
|---|---|---|
| Media | `c01838aee5bf7931e4c4fda84c2425d8f81d495f14fa3e8ad030b93ec2118df0` | `f82cf2b0a4cb0873f1bb392bf7efcb0d17ef16e93e04e9bc2e73d21996490a8b` |
| Progress | `362060d0c005bb8b46a4e94be79a8d723229137ce93cfe1bb744e6d294740256` | `7b6a33720449b956ae3cecadc50a0a3859edaa6d99867c0749baba0e5a09a5f1` |

Media PASS rests on the independent decodes, not the harness. The 2700-second
wrapper fired while `ffprobe -count_frames` software-decoded the recordings.
`ui-path-capture-drill.sh:517–523` prints a misleading zero-frame diagnostic on
an interrupted count; neither exit 124 is relabelled. Receiver startup and
teardown warnings also remain recorded, not a claim of error-free networking.

Retained source receipts: `task-28-phase2-report.md`,
`task-28-integrity-report.md`, `task-28-phase3-gates.md`, and
`task-28-phase3-gates-{observed,proposed}.json`. The observed runtime values were
`untested`; this change performs the explicitly deferred promotion. The staged
proposal's U6-blocked and boot-failed reasons predate the later U6 and boot
receipts and are not copied as current truth.

## Carried findings — still open

These findings belong to the separate U6 switching recording or shutdown, not
either independently decoded 31-minute recording. They do not invalidate those
two media gates and do prevent stronger switching/teardown integrity claims:

- One truncated video PES at EOF: 7,544 bytes present versus 7,921 declared,
  beginning 1,101,848 bytes after the first receiver-byte observation following
  U6 cycle 10; zero TS continuity errors. Teardown cause remains unresolved.
- Twenty equal-PTS pairs at switch boundaries. U6 required monotonic frame
  counts, not unique PTS; no timestamp repair is part of this change.
- 239 retained ffprobe warning lines; no clean-whole-U6-decoder claim.
- Recurring `ceralive-provision.service` shutdown stop timeouts of 90.166984 s
  and 90.206323 s, independent of SIGUSR1/watchdog. The later boot receipt does
  not close this finding.

No board access or measurement was performed for this promotion. In particular,
OPi edge-test/KASAN throughput cannot qualify a production gate. The separate
thermal adapter decision remains owner-pending; no kernel work is included.
