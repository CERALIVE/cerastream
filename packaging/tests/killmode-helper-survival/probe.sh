#!/usr/bin/env bash
# killmode-probe.sh — does a libuvc-shaped reattach helper survive the death of
# the systemd unit whose cgroup it lives in?
#
# usage: killmode-probe.sh <mixed|process> <stop|kill9|watchdog> <runs> [delay_ms]
#
# The unit under test is generated from the SHIPPED cerastream.service so that
# every kill-relevant directive is byte-identical to production. Deviations are
# printed at the top of every run and are limited to:
#   ExecStart / Description / SyslogIdentifier / RuntimeDirectory  (must not
#     collide with a live cerastream.service)
#   After= / Wants=        (ordering only; irrelevant to kill semantics)
#   Restart=no             (keeps the observation window clean)
#   WatchdogSec            (90 -> 5 for the watchdog fault only)
set -uo pipefail

MODE="${1:?mixed|process}"
FAULT="${2:?stop|kill9|watchdog}"
RUNS="${3:-5}"
DELAY_MS="${4:-400}"

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SRC_UNIT="${SRC_UNIT:-${HERE}/../../systemd/cerastream.service}"

# PROBE_USER=1 runs the probe against the per-user systemd manager (no root
# needed). Kill semantics — KillMode/KillSignal/FinalKillSignal and the cgroup
# sweep — are implemented by the same code in the same manager binary, so this
# is a faithful rehearsal; the authoritative run is the system-manager one.
if [ "${PROBE_USER:-0}" = "1" ]; then
  SYSTEMCTL="systemctl --user"
  BIN="${HERE}/holder.bin"
  UNITDIR="${XDG_RUNTIME_DIR}/systemd/user"
  DIR="${XDG_RUNTIME_DIR}/killmode-probe-markers"
  CGROOT="/sys/fs/cgroup"
else
  SYSTEMCTL="systemctl"
  BIN=/usr/local/bin/killmode_holder
  UNITDIR=/run/systemd/system
  DIR=/run/killmode-probe-markers
  CGROOT="/sys/fs/cgroup"
fi
UNIT="${UNITDIR}/killmode-probe.service"

[ -f "$SRC_UNIT" ] || { echo "missing source unit: $SRC_UNIT" >&2; exit 2; }

case "$FAULT" in
  watchdog) WDSEC=5;  PING=noping ;;
  *)        WDSEC=90; PING=ping ;;
esac

# HOLDER_BIN: a prebuilt holder, for a target board that ships no compiler
# (cross-compile with e.g. aarch64-linux-gnu-gcc -static).
if [ -n "${HOLDER_BIN:-}" ]; then
  BIN="$HOLDER_BIN"
else
  cc -O2 -Wall -Wextra -o "$BIN" "${HERE}/holder.c" || exit 2
fi

# ---- generate the unit from the shipped one -------------------------------
mkdir -p "$UNITDIR"
sed -e '/^After=/d' -e '/^Wants=/d' \
    -e "s|^Description=.*|Description=KillMode probe (synthetic libuvc reattach-guard holder)|" \
    -e "s|^ExecStart=.*|ExecStart=${BIN} ${DIR} ${DELAY_MS} ${PING}|" \
    -e "s|^Restart=on-failure|Restart=no|" \
    -e "s|^RuntimeDirectory=cerastream|RuntimeDirectory=killmode-probe|" \
    -e "s|^SyslogIdentifier=.*|SyslogIdentifier=killmode-probe|" \
    -e "s|^WatchdogSec=.*|WatchdogSec=${WDSEC}|" \
    -e "s|^KillMode=.*|KillMode=${MODE}|" \
    -e '/^\[Install\]/,$d' \
    "$SRC_UNIT" > "$UNIT"
grep -q "^KillMode=${MODE}$" "$UNIT" || { echo "unit generation failed" >&2; exit 2; }

echo "=== KillMode=${MODE}  fault=${FAULT}  runs=${RUNS}  helper_delay=${DELAY_MS}ms ==="
echo "--- unit under test (generated from $(basename "$SRC_UNIT")) ---"
grep -vE '^\s*#|^\s*$' "$UNIT"
echo "---"

pass=0; fail=0
for i in $(seq 1 "$RUNS"); do
  $SYSTEMCTL stop killmode-probe.service >/dev/null 2>&1
  rm -rf "$DIR"; mkdir -p "$DIR"
  $SYSTEMCTL daemon-reload
  $SYSTEMCTL reset-failed killmode-probe.service >/dev/null 2>&1
  $SYSTEMCTL start killmode-probe.service || { echo "run $i: START FAILED"; fail=$((fail+1)); continue; }

  for _ in $(seq 1 50); do [ -s "$DIR/helper.pid" ] && [ -s "$DIR/holder.pid" ] && break; sleep 0.1; done
  MAINPID=$($SYSTEMCTL show killmode-probe.service -p MainPID --value)
  HOLDER=$(cat "$DIR/holder.pid" 2>/dev/null)
  HELPER=$(cat "$DIR/helper.pid" 2>/dev/null)
  [ -n "$HELPER" ] || { echo "run $i: helper never armed"; fail=$((fail+1)); continue; }

  if [ "$i" = "1" ]; then
    echo "PRE-FAULT SHAPE (run 1)"
    echo "  MainPID=${MAINPID} holder=${HOLDER} helper=${HELPER}"
    ps -o pid=,ppid=,pgid=,sid=,stat=,comm= -p "$HOLDER" "$HELPER" 2>/dev/null | sed 's/^/  ps  /'
    echo "  holder cgroup: $(tr -d '\n' < "$DIR/holder.cgroup")"
    echo "  helper cgroup: $(tr -d '\n' < "$DIR/helper.cgroup")"
    if [ "$(cat "$DIR/holder.cgroup")" = "$(cat "$DIR/helper.cgroup")" ]; then
      echo "  => SAME CGROUP (the defect under test)"
    else
      echo "  => cgroups differ"
    fi
    CGP=$($SYSTEMCTL show killmode-probe.service -p ControlGroup --value)
    echo "  unit cgroup.procs: $(tr '\n' ' ' < "${CGROOT}${CGP}/cgroup.procs" 2>/dev/null)"
  fi

  t0=$(date +%s.%N)
  case "$FAULT" in
    stop)     $SYSTEMCTL stop killmode-probe.service ;;
    kill9)    kill -9 "$MAINPID" ;;
    watchdog) for _ in $(seq 1 200); do
                kill -0 "$MAINPID" 2>/dev/null || break; sleep 0.1; done ;;
  esac
  # helper delay + systemd's own kill/cleanup job must both have run by now
  sleep 2
  t1=$(date +%s.%N)

  alive=no; kill -0 "$HELPER" 2>/dev/null && alive=yes
  repair=no; [ -f "$DIR/reattach.done" ] && repair=yes
  res=$($SYSTEMCTL show killmode-probe.service -p Result --value)
  dt=$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.2f", b-a}')

  if [ "$repair" = yes ]; then
    verdict="PASS  helper completed the repair"; pass=$((pass+1))
  else
    verdict="FAIL  repair LOST (helper killed with the cgroup)"; fail=$((fail+1))
  fi
  echo "run $i: helper_alive_after=${alive} repair_marker=${repair} unit_result=${res} window=${dt}s -> ${verdict}"
done

$SYSTEMCTL stop killmode-probe.service >/dev/null 2>&1
echo "=== KillMode=${MODE} fault=${FAULT}: ${pass} repaired / ${fail} lost (of ${RUNS}) ==="
