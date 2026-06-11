#!/usr/bin/env bash
#
# boot-parity.sh — cerastream <-> ceracoder boot-parity gate (SKELETON / fail-closed).
#
# THIS IS THE CUTOVER TRIGGER. cerastream may only replace ceracoder in the device
# image once this gate exits 0 (see cerastream/docs/boot-parity-gate.md, "The
# REPOS-removal rule"). Until Task 36 implements the six checks below, each one is a
# TODO that fails closed, so the gate can NEVER pass by accident.
#
# Spec + exact pass criteria : cerastream/docs/boot-parity-gate.md
# Checks derive from:
#   * ceracoder.service        — Type=notify READY=1 + WatchdogSec semantics (CHECK 1-3)
#   * src/gst/frame_liveness.c — frame-stall / zombie-encode behaviour (CHECK 3)
#   * ADR-0001 (transport)     — appsink -> libsrt SRT egress, decodable TS (CHECK 5)
#   * ADR-0002 (control IPC)   — JSON-RPC/UDS reload-config + stop (CHECK 4, CHECK 6)
#
# Usage : bash tests/boot-parity.sh
# Exit  : 0  = all six checks passed (gate GREEN — cutover permitted)
#         !0 = one or more checks failed or are unimplemented (gate RED — fail closed)
#
set -euo pipefail

# Profile under test. The generic (software-encode) profile is ALWAYS required; a
# hardware profile runs only when its board is physically present (see
# boot-parity-gate.md, "Hardware-gated exception").
PROFILE="${BOOT_PARITY_PROFILE:-generic}"

# Streaming engine surface the checks drive (ADR-0002).
UNIT="cerastream.service"
IPC_DIR="${CERASTREAM_IPC_DIR:-/run/cerastream}"

# --- CHECK 1: service active --------------------------------------------------
# `systemctl is-active cerastream` -> active
check_1() {
    echo "CHECK 1: service active"
    echo "TODO: not yet implemented" && exit 1
}

# --- CHECK 2: READY=1 notified within 30s of unit start -----------------------
# Type=notify sd_notify(READY=1) observed (journalctl / timestamp) within 30s of start.
check_2() {
    echo "CHECK 2: sd_notify READY=1 within 30s of unit start"
    echo "TODO: not yet implemented" && exit 1
}

# --- CHECK 3: watchdog liveness on injected pipeline stall --------------------
# Inject a frame-production stall (test hook, mirroring frame_liveness_advancing_at
# going false) -> WATCHDOG ping withheld -> systemd restart within the WatchdogSec window.
check_3() {
    echo "CHECK 3: watchdog restarts engine on injected pipeline stall"
    echo "TODO: not yet implemented" && exit 1
}

# --- CHECK 4: config reload via IPC without restart --------------------------
# reload-config IPC command (ADR-0002) changes bitrate bounds with NO restart; the new
# bound is observable in stats/logs and the unit MainPID is unchanged.
check_4() {
    echo "CHECK 4: IPC reload-config applies new bitrate bounds without restart"
    echo "TODO: not yet implemented" && exit 1
}

# --- CHECK 5: encoded output decodable ---------------------------------------
# Stream 30s to a local SRT listener; ffprobe reports an h264/h265 stream, 0 errors.
check_5() {
    echo "CHECK 5: encoded SRT output decodable (30s, ffprobe, 0 errors)"
    echo "TODO: not yet implemented" && exit 1
}

# --- CHECK 6: graceful stop ---------------------------------------------------
# IPC stop halts the pipeline cleanly; the unit then exits with code 0 and no orphans.
check_6() {
    echo "CHECK 6: graceful IPC stop, clean exit code 0, no orphan processes"
    echo "TODO: not yet implemented" && exit 1
}

# --- Aggregation --------------------------------------------------------------
# Each check runs in a SUBSHELL so a single check's fail-closed `exit 1` cannot abort
# the run: we collect every result and exit non-zero if ANY check failed. This is the
# fail-closed contract — an unimplemented (or failing) check keeps the gate RED.
main() {
    echo "boot-parity gate :: profile=${PROFILE} :: unit=${UNIT} :: ipc=${IPC_DIR}"

    local checks=(check_1 check_2 check_3 check_4 check_5 check_6)
    local failed=0
    local rc

    for check in "${checks[@]}"; do
        rc=0
        ( "${check}" ) || rc=$?
        if [ "${rc}" -eq 0 ]; then
            echo "  -> PASS: ${check}"
        else
            echo "  -> FAIL: ${check} (rc=${rc})"
            failed=$((failed + 1))
        fi
    done

    echo "boot-parity gate :: ${failed} of ${#checks[@]} checks failing"
    if [ "${failed}" -ne 0 ]; then
        echo "GATE RED — cutover blocked (cerastream stays out of image REPOS)"
        exit 1
    fi
    echo "GATE GREEN — all checks passed (cutover permitted on profile=${PROFILE})"
    exit 0
}

main "$@"
