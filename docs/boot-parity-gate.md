# Boot-Parity Gate

The boot-parity gate is the **cutover trigger** for replacing the C `ceracoder`
encoder with the Rust `cerastream` engine. Decision 8 ("cut over as soon as it
boots") is *operationalized* here: "boots" is not a human glance at a terminal — it
is the six machine-checkable assertions below, every one passing on the generic
profile and on every hardware profile whose board is present.

The executable gate lives at [`../tests/boot-parity.sh`](../tests/boot-parity.sh).
**Task 36** implemented each check as the real probe defined in this document: the
gate installs and drives a live systemd-managed `cerastream.service` (Type=notify,
`WatchdogSec`) and stays **fail-closed** — any check that errors keeps the gate RED,
so it can never report green by accident. The recorded generic-profile pass and the
per-board status live in [`notes/boot-parity-results.md`](notes/boot-parity-results.md).
The checks derive from the behaviour `cerastream` must match:

- `ceracoder.service` — `Type=notify` `sd_notify(READY=1)` and the `WatchdogSec`
  hardware-watchdog contract (CHECK 1–3).
- `ceracoder/src/gst/frame_liveness.c` — the frame-stall / zombie-encode detector
  the stall-injection check mirrors (CHECK 3).
- [`adr/ADR-0001-transport-boundary.md`](adr/ADR-0001-transport-boundary.md) — the
  `appsink -> libsrt` SRT egress whose output must be decodable (CHECK 5).
- [`adr/ADR-0002-control-ipc.md`](adr/ADR-0002-control-ipc.md) — the JSON-RPC/UDS
  control plane that drives reload-config and stop (CHECK 4, CHECK 6).

---

## The REPOS-removal rule

This is the single hard rule the gate exists to enforce. It is reproduced here
verbatim so it can be quoted without paraphrase:

> ceracoder may not be removed from image REPOS/versions.yaml until this script
> exits 0 on the generic profile + every hardware profile with an available board

Concretely, that means **all** of the following must hold before `ceracoder` leaves
the device image:

- `REPOS=("srtla" "srt" "ceracoder" "cerastream" "CeraUI")` in
  `image-building-pipeline`'s `fetch-debs.sh` must not drop `ceracoder` (cerastream
  was added once the generic profile passed — Task 37), and
- the `ceracoder:` entry in [`../../versions.yaml`](../../versions.yaml) must not be
  removed,

…until `bash tests/boot-parity.sh` exits `0` on the **generic** profile **and** on
**every hardware profile whose board is available** to the gate runner. This rule is
also referenced by ADR-0002's `SIGHUP`-shim removal trigger (the shim is dropped only
once this gate is green) — the gate is the shared precondition for the cutover.

---

## Hardware-gated exception

The rule says "every hardware profile **with an available board**". A board that is
not physically attached to the gate runner cannot be tested — so a profile may be
*gated out*, but only under this exact, narrow pattern:

- **The generic profile is always required.** It runs software encode (e.g. x264)
  and needs no special board. A skip on the generic profile is never permitted; a
  generic skip is treated as a hard FAIL (gate RED).
- **A hardware profile runs only when its board is present.** Each active hardware profile
  (for example an RK3588 profile) runs the same six
  checks. When the corresponding board is **absent**, the profile is recorded as
  `SKIP (hardware-gated: <profile>, no board)` and is **excluded** from the
  removal predicate — it neither passes nor blocks. It is **never** marked PASS.
- **Board-absence is the only sanctioned reason to skip.** A hardware-gated SKIP is an
  explicit, logged outcome, distinct from PASS and from FAIL. Skipping a check for any
  other reason — a flaky probe, a slow board, "it usually works" — is forbidden and
  counts as FAIL.
- **A hardware gate does not weaken a check.** The check body is identical across
  profiles; only *whether the profile runs at all* is gated on board presence. The
  pass criteria below never relax. Adding, removing, or altering a hardware gate
  requires a plan amendment note (see "Change control" below).

This is what lets the cutover proceed on the boards that exist today without silently
shipping an untested encoder for a board that nobody has on the bench.

---

## Profiles

| Profile | Encode path | Board required | Always required? |
|---------|-------------|----------------|------------------|
| `generic` | software (x264) | none | **yes** |
| `jetson-nano-h264` | NVENC H.264 | Jetson Nano | DEFERRED — not currently planned |
| `jetson-nano-h265` | NVENC H.265 | Jetson Nano | DEFERRED — not currently planned |
| `rk3588-*` | RK MPP | RK3588 | only when board present |

The profile under test is selected with `BOOT_PARITY_PROFILE` (default `generic`).

---

## The six checks

Each check below is a single, machine-evaluable assertion. None requires human
observation. Each states an exact **Command:** and an exact **Pass:** criterion;
prose-only criteria are not permitted.

### CHECK 1: service active

The unit reaches `active` — the most basic liveness signal that the engine started
and stayed up.

- **Command:** `systemctl is-active cerastream.service`
- **Pass:** prints exactly `active` and the command exits `0`. Any other state
  (`activating`, `failed`, `inactive`) is FAIL.

### CHECK 2: READY=1 notified within 30s of unit start

`cerastream.service` is `Type=notify`, matching `ceracoder.service`: the unit only
becomes `active` once the engine calls `sd_notify(READY=1)` — sent as soon as the
control plane (the IPC control socket) is bound and the daemon is healthy. An idle
daemon is ready; readiness does NOT wait for a live stream (ADR-0005). This check
bounds the time-to-ready.

- **Command:** `systemctl start cerastream.service`, then read
  `systemctl show cerastream.service -p ActiveEnterTimestampMonotonic -p ExecMainStartTimestampMonotonic`
  and corroborate against `journalctl -u cerastream.service` for the `READY=1`
  notification.
- **Pass:** the unit reaches `active` (i.e. `sd_notify(READY=1)` is received) within
  **30 s** (`ActiveEnterTimestampMonotonic − ExecMainStartTimestampMonotonic ≤ 30000000 µs`).
  A start that times out, fails, or exceeds 30 s is FAIL.

### CHECK 3: watchdog restarts engine on injected pipeline stall

`cerastream.service` pets `WATCHDOG=1` while frames are produced; when frame
production stalls (the zombie-encode condition `frame_liveness_advancing_at` detects
in `frame_liveness.c`), the ping is withheld and systemd must kill+restart within
`WatchdogSec`. This check injects the stall through a test hook and observes the
systemd-driven restart — no human watching for a freeze.

- **Command:** record `MainPID` via `systemctl show cerastream.service -p MainPID -p NRestarts`;
  trigger the frame-stall test hook (frame production halted, WATCHDOG ping withheld);
  poll `systemctl show cerastream.service -p NRestarts -p MainPID -p Result` for up to
  `WatchdogSec` + grace.
- **Pass:** `NRestarts` increments (equivalently `MainPID` changes) within the
  `WatchdogSec` window, `Result` reflects `watchdog`, and the unit returns to `active`.
  No restart within the window is FAIL.

### CHECK 4: IPC reload-config applies new bitrate bounds without restart

Config hot-reload moves from `SIGHUP` to the `reload-config` IPC request (ADR-0002).
A reload must take effect **without** restarting the process — proving the engine
applies new bitrate bounds in place, observable in stats/logs.

- **Command:** with the engine streaming, record `MainPID`; send a JSON-RPC
  `reload-config` (or `set-bitrate`) request over the control socket
  `${CERASTREAM_IPC_DIR}/control.sock` (default `/run/cerastream/control.sock`) that
  changes `max_bitrate`; then grep the engine stats/`config` event for the new bound
  and re-read `MainPID`.
- **Pass:** the RPC returns a success `result`, the new `max_bitrate` bound appears in
  the stats/`config` event, **and** `MainPID` is unchanged (reload, not restart). A
  restarted process, an unchanged bound, or an RPC error is FAIL.

### CHECK 5: encoded SRT output decodable (30s, ffprobe, 0 errors)

Beyond "it runs", the bytes leaving the encoder must be a valid stream. Per ADR-0001
the engine ships encoded TS over SRT (`appsink -> libsrt`); this check streams to a
local SRT listener and decodes the capture.

- **Command:** start a local SRT listener (`srt://127.0.0.1:<port>?mode=listener`),
  stream for **30 s**, capture to a file, then run
  `ffprobe -v error -show_streams -count_frames <capture>`.
- **Pass:** ffprobe exits `0` with **no** decode errors on stderr and reports a video
  stream whose `codec_name` is `h264` or `hevc`. Any ffprobe error, a missing video
  stream, or a non-h264/h265 codec is FAIL.

### CHECK 6: graceful IPC stop, clean exit code 0, no orphan processes

A clean shutdown must stop the pipeline via IPC and then exit the process with code 0,
leaving nothing behind. The IPC `stop` halts the *streaming pipeline* (ADR-0002:
`stop` is not the OS-process kill); the subsequent unit stop must terminate the
process cleanly with no orphaned GStreamer/child processes.

- **Command:** send a JSON-RPC `stop` request to `${CERASTREAM_IPC_DIR}/control.sock`
  to halt the pipeline; then `systemctl stop cerastream.service`; read
  `systemctl show cerastream.service -p ExecMainStatus -p Result -p MainPID` and scan
  for surviving children (e.g. `pgrep -P <former MainPID>`).
- **Pass:** `ExecMainStatus` is `0`, the unit reaches `inactive`/`dead`, and no orphan
  child process remains. A non-zero exit, a failed stop, or any surviving child is FAIL.

**Amendment (follow-up A, `KillMode=mixed` → `KillMode=process`).** One process may
outlive the unit and is NOT a CHECK 6 failure: libuvc's kernel-driver reattach helper.
It is not a child of the engine — it double-forks to `ppid=1` precisely so the engine
never has to reap it — so the stated command (`pgrep -P <former MainPID>`) never saw it
and its result is unchanged by this amendment. What changed is that the unit no longer
SIGKILLs it: `KillMode=mixed` swept the whole cgroup, killing the helper mid-repair and
leaving the UVC interfaces bound to no driver. The carve-out is bounded and falsifiable:
the helper waits on one pipe EOF, rebinds, and `_exit(0)`s — measured to self-exit within
~2 s. Anything ELSE surviving in the cgroup is still a FAIL, and a helper still alive
well past that bound is a FAIL too. Verify with
`packaging/tests/killmode-helper-survival/`.

---

## Change control

These checks are a contract, not a suggestion. **Do not weaken, skip, or delete a
check without a plan amendment note** explaining why and what replaces it. The only
sanctioned non-run is the board-absence hardware gate above; everything else that does
not PASS is a FAIL that keeps the gate RED and `ceracoder` in the image.

## References

- `ceracoder/packaging/systemd/ceracoder.service` — `Type=notify` READY=1 +
  `WatchdogSec=90` semantics that `cerastream.service` matches (CHECK 1–3).
- `ceracoder/src/gst/frame_liveness.c` — frame-stall detector mirrored by CHECK 3.
- [`adr/ADR-0001-transport-boundary.md`](adr/ADR-0001-transport-boundary.md) — SRT
  egress decoded in CHECK 5.
- [`adr/ADR-0002-control-ipc.md`](adr/ADR-0002-control-ipc.md) — control IPC driving
  CHECK 4 (`reload-config`) and CHECK 6 (`stop`); its `SIGHUP`-shim removal trigger
  is gated on this gate going green.
- [`../../versions.yaml`](../../versions.yaml) — the `ceracoder:` pin this gate
  guards against premature removal.

---

## Disposition (2026-06-11)

The REPOS-removal rule's **generic-profile precondition was met** — the generic
profile ran GREEN on this runner ([`notes/boot-parity-results.md`](notes/boot-parity-results.md))
— and on 2026-06-11 the project decided on **full retirement of `ceracoder`**
rather than dual-shipping. `ceracoder` is out of image
`REPOS` (now `("srtla" "cerastream" "CeraUI" "srtla-send-rs")`), out of `versions.yaml`,
and out of `CeraUI`; the repo is retained on GitHub
(`github.com/CERALIVE/ceracoder`) for history. `cerastream` is the sole
streaming engine.

The RK3588 hardware-gated profiles **remain required-but-unrun**; Jetson profiles are DEFERRED — not
currently planned. They no longer act as a `ceracoder` retention condition and instead track as
cerastream hardware validation — see
[`notes/hardware-validation.md`](notes/hardware-validation.md). The rule text
above is preserved unchanged as the historical contract this disposition
resolves.
