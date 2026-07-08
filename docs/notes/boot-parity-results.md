# Boot-parity gate — recorded run (Task 36)

**Authorization (cutover trigger):** `bash tests/boot-parity.sh` **exits 0 on the
generic profile** with all six checks PASS (transcript below). Per
[`../boot-parity-gate.md`](../boot-parity-gate.md) ("The REPOS-removal rule"), the
generic-profile precondition for removing `ceracoder` from the device image
(`image-building-pipeline` `REPOS` + `versions.yaml`) and for dropping the ADR-0002
`SIGHUP` shim **is satisfied**. Every hardware profile whose board is *present* must
also pass before the actual removal; on this runner no encoder board is attached, so
all hardware profiles are recorded **HARDWARE-GATED** and are excluded from the
removal predicate (they neither pass nor block) — they remain **required and unrun**
until exercised on their boards.

- **Date:** 2026-06-11 (UTC)
- **Binary under test:** `cerastream 2026.6.0+8ebdc15` (release build; includes the
  `run.rs` SIGUSR1 frame-stall test hook this task added for CHECK 3)
- **Runner:** systemd 260, **user scope** (`systemctl --user`), software x264 encode
- **Gate dependencies present:** `srt-live-transmit`, `ffprobe`, `python3`,
  GStreamer `x264enc`/`fallbackswitch`/`mpegtsmux`/`h264parse`

---

## Per-profile results

| Profile | Board required | Present? | Result | Notes |
|---------|----------------|----------|--------|-------|
| `generic` | none (x264 software) | yes | **PASS (exit 0)** | 6/6 checks PASS — cutover authorized on this profile |
| `jetson-nano-h264` | Jetson Nano (NVENC H.264) | no | **DEFERRED — not currently planned** | retained historical row; not a launch gate |
| `jetson-nano-h265` | Jetson Nano (NVENC H.265) | no | **DEFERRED — not currently planned** | retained historical row; not a launch gate |
| `rk3588-h265` | RK3588 (RK MPP) | no | **HARDWARE-GATED** | `SKIP (hardware-gated, no board)`; excluded from predicate |

Board presence is probed by `board_present()` in the gate: `rk3588` in
`/proc/device-tree/compatible` for RK3588. The old Jetson probe is DEFERRED — not
currently planned. A board-absent
hardware profile prints `SKIP (hardware-gated: <profile>, no board)` and exits 0
without running the checks — the only sanctioned non-run (boot-parity-gate.md,
"Hardware-gated exception"). It is **never** recorded as PASS.

## Generic profile — the six checks

| # | Check | Evidence |
|---|-------|----------|
| 1 | service active | `systemctl is-active cerastream.service` → `active` |
| 2 | READY=1 within 30s | `ActiveEnter − ExecMainStart = 33303 µs` (≤ 30 000 000 µs); `READY=1` in journal |
| 3 | watchdog restart on stall | SIGUSR1 stall hook → `NRestarts 0→1`, `Result=watchdog`, unit active again |
| 4 | reload-config without restart | `reload-config max_bitrate=3000` → live `bitrate` event shows `max_bitrate=3000`; `MainPID` unchanged |
| 5 | encoded output decodable | 30 s SRT capture (798 812 B) → `ffprobe` clean, `codec_name=h264`, 0 errors |
| 6 | graceful stop, no orphans | IPC `stop` → `idle`; `systemctl stop` → `ExecMainStatus=0`, `inactive`, no orphan children |

Final line: `GATE GREEN — all checks passed (cutover permitted on profile=generic)`.

## Negative test (fail-closed proof)

Running the gate against a deliberately broken engine
(`BOOT_PARITY_BIN=$(command -v false)`) reproduces the gate's RED path: the unit
never reaches `active`, all six checks FAIL, and the gate exits non-zero
(`GATE RED — cutover blocked`). This confirms a failing engine cannot yield a false
GREEN.

---

## How to reproduce

```bash
# generic (always required)
bash cerastream/tests/boot-parity.sh                       # -> exit 0, GATE GREEN

# a hardware profile (runs the six checks only if its board is present)
BOOT_PARITY_PROFILE=rk3588-h265 bash cerastream/tests/boot-parity.sh

# fail-closed sanity check
BOOT_PARITY_BIN=$(command -v false) bash cerastream/tests/boot-parity.sh   # -> exit 1, GATE RED
```

Knobs: `BOOT_PARITY_SCOPE` (`system`/`user`, default auto by uid), `BOOT_PARITY_BIN`,
`BOOT_PARITY_WATCHDOG_SEC` (default 10), `BOOT_PARITY_STREAM_SECS` (default 30).
Artifacts (config, captures, ffprobe output, the IPC helper) land in the gitignored
`cerastream/test-results/boot-parity/<profile>/` (Rule D: never above the repo root).

## REPOS-removal predicate status

- generic profile: **GREEN** ✅
- hardware profiles with a board present: **none on this runner** — all HARDWARE-GATED
- → `ceracoder` removal from `REPOS`/`versions.yaml` and the `SIGHUP`-shim drop remain
  blocked until the present-board hardware profiles are also green on their boards.

## Disposition (2026-06-11)

The generic-profile precondition of the REPOS-removal rule was met (GREEN
above), and the project decided on **full retirement of `ceracoder`** on
2026-06-11 rather than dual-shipping: `ceracoder` is out of image `REPOS`
(now `("srtla" "cerastream" "CeraUI" "srtla-send-rs")`), out of `versions.yaml`, and out
of `CeraUI`; the repo is retained on GitHub for history. RK3588 hardware profiles
remain **required-but-unrun** and now track as cerastream hardware validation;
Jetson profiles are DEFERRED — not currently planned (`docs/notes/hardware-validation.md`), no longer as a
retention condition. The predicate status recorded above is preserved as the
historical state at the time of the run.
