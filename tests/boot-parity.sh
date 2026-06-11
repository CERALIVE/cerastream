#!/usr/bin/env bash
#
# boot-parity.sh — cerastream <-> ceracoder boot-parity gate (Task 36 implementation).
#
# THIS IS THE CUTOVER TRIGGER. cerastream may only replace ceracoder in the device
# image once this gate exits 0 on the generic profile + every hardware profile whose
# board is present (see cerastream/docs/boot-parity-gate.md, "The REPOS-removal rule").
# Each of the six checks below is a real, machine-evaluable probe against a live
# systemd-managed cerastream.service. The aggregation is fail-closed: a check that
# errors for any reason keeps the gate RED.
#
# Spec + exact pass criteria : cerastream/docs/boot-parity-gate.md
# Checks derive from:
#   * cerastream.service       — Type=notify READY=1 + WatchdogSec semantics (CHECK 1-3)
#   * watchdog.rs StallHook     — SIGUSR1 frame-stall test hook (CHECK 3)
#   * ADR-0001 (transport)      — appsink -> libsrt SRT egress, decodable TS (CHECK 5)
#   * ADR-0002 (control IPC)    — JSON-RPC/UDS reload-config + stop (CHECK 4, CHECK 6)
#
# Usage  : bash tests/boot-parity.sh
# Profile: BOOT_PARITY_PROFILE (default generic; hardware profiles SKIP when no board)
# Scope  : BOOT_PARITY_SCOPE   (auto -> system as root, else user)
# Exit   : 0  = all six checks passed (gate GREEN — cutover permitted on this profile)
#               OR a hardware profile SKIPped for board absence (excluded from predicate)
#          !0 = one or more checks failed / setup failed (gate RED — fail closed)
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

# Profile under test. The generic (software-encode) profile is ALWAYS required; a
# hardware profile runs only when its board is physically present (see
# boot-parity-gate.md, "Hardware-gated exception").
PROFILE="${BOOT_PARITY_PROFILE:-generic}"

# Streaming engine surface the checks drive (ADR-0002).
UNIT="${BOOT_PARITY_UNIT:-cerastream.service}"

# Gate tuning. A short WatchdogSec keeps CHECK 3 fast; the engine caps its ping
# cadence to WatchdogSec/2 at runtime, so this never relaxes a pass criterion.
WATCHDOG_SEC="${BOOT_PARITY_WATCHDOG_SEC:-10}"
STREAM_SECS="${BOOT_PARITY_STREAM_SECS:-30}"

# --- systemd scope (system as root; user otherwise) ---------------------------
SCOPE="${BOOT_PARITY_SCOPE:-auto}"
if [ "${SCOPE}" = auto ]; then
    if [ "$(id -u)" -eq 0 ]; then SCOPE=system; else SCOPE=user; fi
fi
if [ "${SCOPE}" = user ]; then
    SCTL=(systemctl --user)
    JCTL=(journalctl --user)
    UNIT_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"
    IPC_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/cerastream"
else
    SCTL=(systemctl)
    JCTL=(journalctl)
    UNIT_DIR="/etc/systemd/system"
    IPC_DIR="/run/cerastream"
fi

# Repo-local, gitignored artifact dir (Rule D: never escape the repo root).
WORK="${REPO_ROOT}/test-results/boot-parity/${PROFILE}"
CONFIG="${WORK}/boot-parity.toml"
SOCK="${IPC_DIR}/control.sock"
INSTALLED=0

# --- engine binary ------------------------------------------------------------
if [ -n "${BOOT_PARITY_BIN:-}" ]; then
    BIN="${BOOT_PARITY_BIN}"
elif [ -x "${REPO_ROOT}/target/release/cerastream" ]; then
    BIN="${REPO_ROOT}/target/release/cerastream"
elif [ -x "${REPO_ROOT}/target/debug/cerastream" ]; then
    BIN="${REPO_ROOT}/target/debug/cerastream"
elif command -v cerastream >/dev/null 2>&1; then
    BIN="$(command -v cerastream)"
else
    echo "boot-parity: no cerastream binary (build it or set BOOT_PARITY_BIN)" >&2
    exit 1
fi

# --- helpers ------------------------------------------------------------------
die()       { echo "  [FAIL] $*"; exit 1; }
die_setup() { echo "boot-parity: setup error: $*" >&2; exit 1; }

unit_prop() { "${SCTL[@]}" show "${UNIT}" -p "$1" --value 2>/dev/null || true; }
main_pid()  { unit_prop MainPID; }
is_active() { "${SCTL[@]}" is-active "${UNIT}" 2>/dev/null || true; }
start_unit(){ "${SCTL[@]}" start "${UNIT}"; }
stop_unit() { "${SCTL[@]}" stop "${UNIT}" 2>/dev/null || true; }
reset_unit(){ "${SCTL[@]}" reset-failed "${UNIT}" 2>/dev/null || true; }

free_port() {
    python3 -c 'import socket;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()'
}

wait_active() {  # $1 budget seconds
    local end=$(( SECONDS + ${1:-30} ))
    while [ "${SECONDS}" -lt "${end}" ]; do
        [ "$(is_active)" = active ] && return 0
        sleep 0.3
    done
    return 1
}

wait_sock() {
    local end=$(( SECONDS + 10 ))
    while [ "${SECONDS}" -lt "${end}" ]; do
        [ -S "${SOCK}" ] && return 0
        sleep 0.2
    done
    return 1
}

begin_receiver() {  # $1 port $2 outfile -> echoes srt-live-transmit pid
    : > "$2"
    srt-live-transmit "srt://:$1?mode=listener&latency=200" "file://con" >"$2" 2>/dev/null &
    echo $!
}

ipc() { python3 "${WORK}/ipc.py" "$1" "${SOCK}" "${@:2}"; }

# Bring up a live stream against a local SRT listener; fail the check if it does
# not reach the streaming state (shared by CHECK 4/5/6).
start_stream() {  # $1 port -> writes start reply to stdout
    python3 "${WORK}/ipc.py" call "${SOCK}" start \
        "{\"pipeline\":\"generic_test_pattern\",\"srt\":{\"host\":\"127.0.0.1\",\"port\":$1,\"latency_ms\":200},\"bitrate\":{\"min_bitrate\":500,\"max_bitrate\":6000}}"
}

# --- CHECK 1: service active --------------------------------------------------
# `systemctl is-active cerastream.service` -> active
check_1() {
    echo "CHECK 1: service active"
    stop_unit; reset_unit
    start_unit || die "systemctl start ${UNIT} failed"
    local st; st="$(is_active)"
    echo "  systemctl is-active ${UNIT} -> ${st}"
    [ "${st}" = active ] || die "is-active=${st} (expected active)"
    stop_unit
    echo "CHECK 1 PASS: ${UNIT} reached active"
}

# --- CHECK 2: READY=1 notified within 30s of unit start -----------------------
# Type=notify sd_notify(READY=1); active is reached only once READY=1 arrives, so
# (ActiveEnter - ExecMainStart) bounds time-to-ready; corroborated in the journal.
check_2() {
    echo "CHECK 2: sd_notify READY=1 within 30s of unit start"
    stop_unit; reset_unit
    start_unit || die "systemctl start ${UNIT} failed"
    wait_active 30 || die "unit not active within 30s of start"
    local aenter estart delta
    aenter="$(unit_prop ActiveEnterTimestampMonotonic)"
    estart="$(unit_prop ExecMainStartTimestampMonotonic)"
    [ -n "${aenter}" ] && [ -n "${estart}" ] && [ "${aenter}" -gt 0 ] && [ "${estart}" -gt 0 ] \
        || die "missing start timestamps (ActiveEnter=${aenter} ExecMainStart=${estart})"
    delta=$(( aenter - estart ))
    echo "  ActiveEnterTimestampMonotonic=${aenter}us ExecMainStartTimestampMonotonic=${estart}us delta=${delta}us"
    { [ "${delta}" -ge 0 ] && [ "${delta}" -le 30000000 ]; } || die "time-to-ready ${delta}us exceeds 30s"
    if "${JCTL[@]}" -u "${UNIT}" -n 80 --no-pager 2>/dev/null | grep -q "READY=1"; then
        echo "  journal: 'READY=1' notification observed"
    else
        echo "  journal: READY=1 line not captured (timestamp delta is authoritative)"
    fi
    stop_unit
    echo "CHECK 2 PASS: time-to-ready ${delta}us <= 30000000us (READY=1 within 30s)"
}

# --- CHECK 3: watchdog liveness on injected pipeline stall --------------------
# SIGUSR1 engages the StallHook (watchdog.rs) -> WATCHDOG ping withheld -> systemd
# WatchdogSec lapses -> Result=watchdog kill + Restart=on-failure respawn.
check_3() {
    echo "CHECK 3: watchdog restarts engine on injected pipeline stall"
    stop_unit; reset_unit
    start_unit || die "systemctl start ${UNIT} failed"
    wait_active 30 || die "unit not active before stall injection"
    local pid0 nr0 wsec
    pid0="$(main_pid)"; nr0="$(unit_prop NRestarts)"; nr0="${nr0:-0}"
    wsec="$(unit_prop WatchdogUSec)"
    echo "  before: MainPID=${pid0} NRestarts=${nr0} WatchdogUSec=${wsec}"
    { [ -n "${pid0}" ] && [ "${pid0}" != 0 ]; } || die "no MainPID to signal"
    kill -USR1 "${pid0}" || die "failed to send SIGUSR1 to MainPID ${pid0}"
    echo "  injected frame-stall test hook (SIGUSR1 -> ${pid0}); WATCHDOG ping now withheld"

    local budget=$(( WATCHDOG_SEC + 25 ))
    local end=$(( SECONDS + budget ))
    local nr1 pid1 restarted=0 saw_watchdog=0 result
    while [ "${SECONDS}" -lt "${end}" ]; do
        result="$(unit_prop Result)"
        [ "${result}" = watchdog ] && saw_watchdog=1
        nr1="$(unit_prop NRestarts)"; nr1="${nr1:-0}"
        pid1="$(main_pid)"
        [ "${nr1}" -gt "${nr0}" ] && restarted=1
        { [ "${restarted}" = 1 ] && [ "$(is_active)" = active ]; } && break
        sleep 0.3
    done
    [ "${restarted}" = 1 ] || die "no restart within ${budget}s (NRestarts stayed ${nr0})"
    echo "  after: NRestarts ${nr0}->${nr1} MainPID ${pid0}->${pid1}"
    if [ "${saw_watchdog}" = 1 ] \
        || "${JCTL[@]}" -u "${UNIT}" --no-pager 2>/dev/null | grep -qi "watchdog timeout"; then
        echo "  restart cause: Result=watchdog (WatchdogSec lapsed)"
    else
        die "restart was not watchdog-driven (Result never 'watchdog', no journal watchdog timeout)"
    fi
    wait_active 30 || die "unit did not return to active after the watchdog restart"
    stop_unit
    echo "CHECK 3 PASS: stall -> watchdog restart (NRestarts ${nr0}->${nr1}), unit active again"
}

# --- CHECK 4: config reload via IPC without restart --------------------------
# reload-config (ADR-0002) lowers max_bitrate live; the new bound shows up in the
# periodic bitrate event and MainPID is unchanged (reload, not restart).
check_4() {
    echo "CHECK 4: IPC reload-config applies new bitrate bounds without restart"
    stop_unit; reset_unit
    local port cap rx
    port="$(free_port)"; cap="${WORK}/check4-received.ts"
    rx="$(begin_receiver "${port}" "${cap}")"
    sleep 0.7
    start_unit || { kill "${rx}" 2>/dev/null || true; die "systemctl start failed"; }
    wait_active 30 || { kill "${rx}" 2>/dev/null || true; die "unit not active"; }
    wait_sock     || { kill "${rx}" 2>/dev/null || true; die "control.sock not created"; }

    local sj; sj="$(start_stream "${port}")" || true
    echo "${sj}" | grep -q '"state":"streaming"' \
        || { kill "${rx}" 2>/dev/null || true; die "stream did not start: ${sj}"; }
    local pid0; pid0="$(main_pid)"
    echo "  streaming (MainPID=${pid0}); reload-config max_bitrate 6000 -> 3000"

    local orc=0
    ipc observe-bitrate 3000 8 >"${WORK}/check4-observe.txt" 2>&1 || orc=$?
    local pid1; pid1="$(main_pid)"
    python3 "${WORK}/ipc.py" call "${SOCK}" stop null >/dev/null 2>&1 || true
    kill "${rx}" 2>/dev/null || true; wait "${rx}" 2>/dev/null || true
    sed 's/^/  /' "${WORK}/check4-observe.txt"
    stop_unit
    [ "${orc}" = 0 ] || die "new max_bitrate=3000 never observed in live bitrate events"
    { [ -n "${pid0}" ] && [ "${pid0}" = "${pid1}" ]; } || die "MainPID changed ${pid0}->${pid1} (reload caused a restart)"
    echo "  MainPID unchanged across reload: ${pid0}"
    echo "CHECK 4 PASS: reload-config applied live (max_bitrate=3000 observed, no restart)"
}

# --- CHECK 5: encoded output decodable ---------------------------------------
# Stream 30s to a local SRT listener; ffprobe must report an h264/h265 video
# stream with zero decode errors.
check_5() {
    echo "CHECK 5: encoded SRT output decodable (${STREAM_SECS}s, ffprobe, 0 errors)"
    stop_unit; reset_unit
    local port cap rx
    port="$(free_port)"; cap="${WORK}/check5-received.ts"
    rx="$(begin_receiver "${port}" "${cap}")"
    sleep 0.7
    start_unit || { kill "${rx}" 2>/dev/null || true; die "systemctl start failed"; }
    wait_active 30 || { kill "${rx}" 2>/dev/null || true; die "unit not active"; }
    wait_sock     || { kill "${rx}" 2>/dev/null || true; die "control.sock not created"; }

    local sj; sj="$(start_stream "${port}")" || true
    echo "${sj}" | grep -q '"state":"streaming"' \
        || { kill "${rx}" 2>/dev/null || true; die "stream did not start: ${sj}"; }
    echo "  streaming ${STREAM_SECS}s to srt://127.0.0.1:${port} -> ${cap}"
    sleep "${STREAM_SECS}"
    python3 "${WORK}/ipc.py" call "${SOCK}" stop null >/dev/null 2>&1 || true
    sleep 0.5
    kill "${rx}" 2>/dev/null || true; wait "${rx}" 2>/dev/null || true
    stop_unit

    local sz; sz="$(stat -c%s "${cap}" 2>/dev/null || echo 0)"
    echo "  received ${sz} bytes"
    [ "${sz}" -gt 20000 ] || die "received capture too small (${sz}B) — SRT egress not flowing"

    local pout prc=0
    pout="$(ffprobe -v error -show_entries stream=codec_type,codec_name \
        -of default=noprint_wrappers=1 "${cap}" 2>"${WORK}/check5-ffprobe.err")" || prc=$?
    local perr; perr="$(cat "${WORK}/check5-ffprobe.err")"
    echo "${pout}" | sed 's/^/  ffprobe: /'
    [ "${prc}" = 0 ] || die "ffprobe exit ${prc}"
    [ -z "${perr}" ] || die "ffprobe reported decode errors: ${perr}"
    echo "${pout}" | grep -q "codec_type=video" || die "no video stream in capture"
    echo "${pout}" | grep -Eq "codec_name=(h264|hevc)" || die "video codec is not h264/h265: ${pout}"
    echo "CHECK 5 PASS: ${sz}B decodable, ffprobe-clean h264/h265, 0 errors"
}

# --- CHECK 6: graceful stop ---------------------------------------------------
# IPC stop halts the pipeline; systemctl stop then exits the process with code 0
# and leaves no orphan children.
check_6() {
    echo "CHECK 6: graceful IPC stop, clean exit code 0, no orphan processes"
    stop_unit; reset_unit
    local port cap rx
    port="$(free_port)"; cap="${WORK}/check6-received.ts"
    rx="$(begin_receiver "${port}" "${cap}")"
    sleep 0.7
    start_unit || { kill "${rx}" 2>/dev/null || true; die "systemctl start failed"; }
    wait_active 30 || { kill "${rx}" 2>/dev/null || true; die "unit not active"; }
    wait_sock     || { kill "${rx}" 2>/dev/null || true; die "control.sock not created"; }

    local sj; sj="$(start_stream "${port}")" || true
    echo "${sj}" | grep -q '"state":"streaming"' \
        || { kill "${rx}" 2>/dev/null || true; die "stream did not start: ${sj}"; }
    local pid0; pid0="$(main_pid)"

    local stopj; stopj="$(python3 "${WORK}/ipc.py" call "${SOCK}" stop null)" || true
    echo "${stopj}" | grep -q '"state":"idle"' || { kill "${rx}" 2>/dev/null || true; die "IPC stop did not reach idle: ${stopj}"; }
    echo "  IPC stop -> idle (pipeline halted); MainPID ${pid0} still running: $([ -d "/proc/${pid0}" ] && echo yes || echo no)"

    stop_unit
    kill "${rx}" 2>/dev/null || true; wait "${rx}" 2>/dev/null || true

    local status result active orph
    status="$(unit_prop ExecMainStatus)"
    result="$(unit_prop Result)"
    active="$(is_active)"
    orph="$(pgrep -P "${pid0}" 2>/dev/null || true)"
    echo "  after systemctl stop: ExecMainStatus=${status} Result=${result} is-active=${active} orphans='${orph}'"
    [ "${status}" = 0 ] || die "ExecMainStatus=${status} (expected 0)"
    [ "${active}" = inactive ] || die "unit did not reach inactive (is-active=${active})"
    [ -z "${orph}" ] || die "orphan children of former MainPID ${pid0}: ${orph}"
    echo "CHECK 6 PASS: ExecMainStatus=0, unit inactive, no orphan processes"
}

# --- board presence (hardware-gated exception) --------------------------------
board_present() {
    case "$1" in
        generic) return 0 ;;
        jetson-nano-*) [ -f /etc/nv_tegra_release ] ;;
        rk3588*) grep -qi 'rk3588' /proc/device-tree/compatible 2>/dev/null ;;
        *) return 1 ;;
    esac
}

# --- setup / teardown ---------------------------------------------------------
write_ipc_helper() {
    cat > "${WORK}/ipc.py" <<'PY'
#!/usr/bin/env python3
"""Minimal JSON-RPC/NDJSON client over cerastream's control.sock (ADR-0002)."""
import sys, socket, json, time

class Conn:
    def __init__(self, path):
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.s.settimeout(10)
        self.s.connect(path)
        self.buf = b""
        self.id = 0

    def send(self, method, params=None):
        self.id += 1
        msg = {"jsonrpc": "2.0", "id": self.id, "method": method}
        if params is not None:
            msg["params"] = params
        self.s.sendall((json.dumps(msg) + "\n").encode())
        return self.id

    def readline(self, timeout):
        if timeout <= 0:
            return None
        self.s.settimeout(timeout)
        while b"\n" not in self.buf:
            try:
                chunk = self.s.recv(65536)
            except socket.timeout:
                return None
            if not chunk:
                return None
            self.buf += chunk
        line, _, self.buf = self.buf.partition(b"\n")
        return json.loads(line.decode())

    def reply(self, rid, timeout):
        end = time.time() + timeout
        while time.time() < end:
            m = self.readline(end - time.time())
            if m and m.get("id") == rid:
                return m
        return None

def hello(c):
    rid = c.send("hello", {"protocol": "cerastream-ipc/1", "client": "boot-parity/1"})
    return c.reply(rid, 5)

def main():
    op, path = sys.argv[1], sys.argv[2]
    c = Conn(path)
    h = hello(c)
    if not h or "result" not in h:
        print(json.dumps({"error": "hello failed", "got": h}))
        sys.exit(2)

    if op == "call":
        method = sys.argv[3]
        params = None
        if len(sys.argv) > 4 and sys.argv[4] not in ("", "null"):
            params = json.loads(sys.argv[4])
        rid = c.send(method, params)
        rep = c.reply(rid, 10)
        if rep is None:
            print(json.dumps({"error": "no reply", "method": method}))
            sys.exit(3)
        print(json.dumps(rep, separators=(",", ":")))
        sys.exit(0 if "result" in rep else 3)

    if op == "observe-bitrate":
        new_max = int(sys.argv[3])
        timeout = float(sys.argv[4]) if len(sys.argv) > 4 else 8.0
        c.reply(c.send("subscribe-events", None), 5)
        rid = c.send("reload-config", {"bitrate": {"max_bitrate": new_max}})
        reload_rep, observed, end = None, False, time.time() + timeout
        while time.time() < end:
            m = c.readline(end - time.time())
            if not m:
                continue
            if m.get("id") == rid:
                reload_rep = m
            elif m.get("method") == "event":
                p = m.get("params", {})
                if p.get("type") == "bitrate" and p.get("max_bitrate") == new_max:
                    observed = True
                    break
        print("reload_reply=" + json.dumps(reload_rep))
        print("live_bitrate_event max_bitrate=%d : %s" % (new_max, "OBSERVED" if observed else "TIMEOUT"))
        sys.exit(0 if observed else 4)

    print(json.dumps({"error": "unknown op", "op": op}))
    sys.exit(2)

main()
PY
}

write_unit() {
    [ -e "${UNIT_DIR}/${UNIT}" ] && die_setup "refusing to clobber existing ${UNIT_DIR}/${UNIT}"
    mkdir -p "${UNIT_DIR}"
    cat > "${UNIT_DIR}/${UNIT}" <<EOF
[Unit]
Description=CeraStream boot-parity gate (generated; profile=${PROFILE})
After=network-online.target
StartLimitIntervalSec=0

[Service]
Type=notify
NotifyAccess=main
RuntimeDirectory=cerastream
RuntimeDirectoryMode=0750
Environment=CERASTREAM_IPC_DIR=${IPC_DIR}
Environment=CERASTREAM_WATCHDOG_PING_MS=2000
Environment=CERASTREAM_RUN_TICK_MS=200
Environment=GST_DEBUG=1
${GST_PLUGIN_PATH:+Environment=GST_PLUGIN_PATH=${GST_PLUGIN_PATH}}
ExecStart=${BIN} run --config ${CONFIG}
Restart=on-failure
RestartSec=1
WatchdogSec=${WATCHDOG_SEC}
KillMode=mixed
SyslogIdentifier=cerastream
EOF
    INSTALLED=1
    "${SCTL[@]}" daemon-reload
}

setup() {
    command -v srt-live-transmit >/dev/null 2>&1 || die_setup "srt-live-transmit not installed"
    command -v ffprobe          >/dev/null 2>&1 || die_setup "ffprobe not installed"
    command -v python3          >/dev/null 2>&1 || die_setup "python3 not installed"
    "${SCTL[@]}" show --property=Version >/dev/null 2>&1 || die_setup "systemctl (${SCOPE} scope) unavailable"

    mkdir -p "${WORK}"
    cat > "${CONFIG}" <<'EOF'
[general]
min_bitrate = 500
max_bitrate = 6000
balancer = "adaptive"

[srt]
latency = 200
EOF
    write_ipc_helper
    write_unit
}

cleanup() {
    stop_unit
    reset_unit
    if [ "${INSTALLED}" = 1 ]; then
        rm -f "${UNIT_DIR}/${UNIT}" 2>/dev/null || true
        "${SCTL[@]}" daemon-reload 2>/dev/null || true
    fi
}
trap cleanup EXIT

# --- Aggregation --------------------------------------------------------------
# Each check runs in a SUBSHELL so a single check's fail-closed `die`/`exit 1`
# cannot abort the run: every result is collected and the gate exits non-zero if
# ANY check failed. This is the fail-closed contract.
main() {
    echo "boot-parity gate :: profile=${PROFILE} :: scope=${SCOPE} :: unit=${UNIT}"
    echo "                 :: bin=${BIN}"
    echo "                 :: ipc=${IPC_DIR} :: watchdog=${WATCHDOG_SEC}s"

    if ! board_present "${PROFILE}"; then
        echo "SKIP (hardware-gated: ${PROFILE}, no board)"
        echo "  ${PROFILE} needs a physical board absent from this runner; excluded from the"
        echo "  removal predicate (neither PASS nor FAIL) per boot-parity-gate.md."
        exit 0
    fi

    setup

    local checks=(check_1 check_2 check_3 check_4 check_5 check_6)
    local failed=0 rc
    for check in "${checks[@]}"; do
        rc=0
        ( "${check}" ) || rc=$?
        if [ "${rc}" -eq 0 ]; then
            echo "  -> PASS: ${check}"
        else
            echo "  -> FAIL: ${check} (rc=${rc})"
            failed=$(( failed + 1 ))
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
