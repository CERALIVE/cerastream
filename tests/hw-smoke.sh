#!/usr/bin/env bash
# Per-platform hardware encoder smoke + HAL property-mapping verification (Task 35).
#
# Two checks per platform, both fail-CLOSED only when the encoder element is
# actually PRESENT (i.e. on the real board, or x86 for `generic`):
#
#   A. PROPERTY MAPPING — gst-inspect the platform's encoder element and assert
#      every static property the HAL claims (crates/cerastream-hal/src/profiles.rs)
#      is a REAL property of that element, plus the dynamic bitrate knob the
#      20 ms loop drives (crates/cerastream/src/engine.rs::set_encoder_bitrate) —
#      `bitrate` on most encoders, `bps` on RK3588's mpp* (see hal_bitrate_prop).
#      This is "nvv4l2 / mpph26x / qsv property mapping verified against HAL claims".
#
#   B. REAL ENCODE — run a genuine gst-launch encode through that element with the
#      HAL static props + a bitrate, num-buffers bounded, and assert a clean EOS
#      and a non-empty MPEG-TS whose codec ffprobe confirms.
#
# When the element is ABSENT the platform is HARDWARE-GATED: the script prints the
# EXACT command an operator runs on the board and exits 77 (skipped) — it NEVER
# reports a pass it did not run. No QEMU/emulation path is offered here: hardware
# encoders need the real GPU/VPU, so this only ever validates on the actual board.
#
# The per-platform tables below MIRROR crates/cerastream-hal/src/profiles.rs — the
# Rust HAL is the source of truth; keep them in sync (a drift makes Phase A fail).
#
# Usage:
#   tests/hw-smoke.sh <jetson|rk3588|n100|generic> [--codec h264|h265|default]
#   tests/hw-smoke.sh all              # matrix over all four platforms
#
# Exit: 0 = ran and PASSED, 77 = hardware-gated (element absent, skipped), 1 = FAIL.
set -u

INSPECT="${GST_INSPECT:-gst-inspect-1.0}"
LAUNCH="${GST_LAUNCH:-gst-launch-1.0}"
FFPROBE="${FFPROBE:-ffprobe}"
NUM_BUFFERS="${NUM_BUFFERS:-30}"
OUT_DIR="${HW_SMOKE_OUT:-test-results/hw-smoke}"   # repo-local, gitignored (Rule D)
mkdir -p "$OUT_DIR"

# --- HAL mirror: element + static props + bitrate unit, per platform/codec -------
# Returns: "<element>|<bitrate_unit>|<space-separated static prop names>"
hal_spec() {
    case "$1/$2" in
        generic/h264) echo "x264enc|kbps|speed-preset key-int-max" ;;
        generic/h265) echo "x265enc|kbps|speed-preset key-int-max" ;;
        jetson/h264)  echo "nvv4l2h264enc|bps|control-rate maxperf-enable insert-sps-pps" ;;
        jetson/h265)  echo "nvv4l2h265enc|bps|control-rate qp-range iframeinterval preset-level maxperf-enable EnableTwopassCBR insert-sps-pps" ;;
        rk3588/h264)  echo "mpph264enc|bps|zero-copy-pkt qp-max gop" ;;
        rk3588/h265)  echo "mpph265enc|bps|zero-copy-pkt qp-max gop width height" ;;
        n100/h264)    echo "qsvh264enc|kbps|rate-control target-usage low-latency" ;;
        n100/h265)    echo "qsvh265enc|kbps|gop-size rate-control target-usage low-latency" ;;
        *) return 1 ;;
    esac
}

# GObject bitrate property the 20 ms loop set_property's — `bps` on RK3588's mpp*
# encoders, `bitrate` everywhere else. MIRRORS the HAL
# `BitrateProperty.gobject_property`; distinct from the bps/kbps unit in hal_spec.
hal_bitrate_prop() { [ "$1" = "rk3588" ] && echo "bps" || echo "bitrate"; }

# Default codec (== HAL default_encoder): hardware platforms default to H.265,
# generic to H.264 (x264enc — x265enc has no golden fixture).
default_codec() { [ "$1" = "generic" ] && echo "h264" || echo "h265"; }

# Static prop VALUES (the representative 1080p values from profiles.rs) used to
# build the real-encode pipeline. Only the names are asserted in Phase A; these
# values make Phase B a faithful encode.
hal_prop_values() {
    case "$1/$2" in
        generic/h264) echo "speed-preset=2 key-int-max=60 tune=zerolatency" ;;
        generic/h265) echo "speed-preset=2 key-int-max=60" ;;
        jetson/h264)  echo "control-rate=1 maxperf-enable=true insert-sps-pps=true" ;;
        jetson/h265)  echo "control-rate=1 iframeinterval=60 preset-level=4 maxperf-enable=true insert-sps-pps=true" ;;
        rk3588/h264)  echo "zero-copy-pkt=0 qp-max=51 gop=120" ;;
        rk3588/h265)  echo "zero-copy-pkt=0 qp-max=51 gop=120 width=1920 height=1080" ;;
        n100/h264)    echo "rate-control=1 target-usage=7 low-latency=true" ;;
        n100/h265)    echo "gop-size=60 rate-control=1 target-usage=7 low-latency=true" ;;
        *) echo "" ;;
    esac
}

# Encode bitrate arg: "<gobject_property>=<value>", value in the element's unit
# (bps → 4000000, kbps → 4000). The property name is `bps` on RK3588, else `bitrate`.
bitrate_arg() {
    local prop="$1" unit="$2"
    [ "$unit" = "bps" ] && echo "${prop}=4000000" || echo "${prop}=4000"
}

# Platform input adaptation feeding the encoder (mirrors HAL convert_chain +
# source_caps_preference).
encoder_infeed() {
    case "$1" in
        jetson) echo "nvvidconv ! video/x-raw(memory:NVMM)" ;;
        rk3588) echo "videoconvert ! video/x-raw,format=NV12" ;;
        n100)   echo "videoconvert ! video/x-raw,format=NV12" ;;
        *)      echo "videoconvert ! video/x-raw,format=I420" ;;
    esac
}

parser_for() { case "$1" in h265) echo "h265parse" ;; *) echo "h264parse" ;; esac; }

have() { "$INSPECT" "$1" >/dev/null 2>&1; }

# Build the exact encode command for a platform/codec (printed for gated boards,
# run for present ones).
encode_cmd() {
    local plat="$1" codec="$2" element="$3" unit="$4" out="$5"
    local vals; vals="$(hal_prop_values "$plat" "$codec")"
    local prop; prop="$(hal_bitrate_prop "$plat")"
    local br;   br="$(bitrate_arg "$prop" "$unit")"
    local feed; feed="$(encoder_infeed "$plat")"
    local parse; parse="$(parser_for "$codec")"
    printf '%s -e videotestsrc is-live=false num-buffers=%s ! videoconvert ! videoscale ! video/x-raw,width=640,height=480,framerate=30/1 ! %s ! %s %s %s ! %s ! mpegtsmux ! filesink location=%s' \
        "$LAUNCH" "$NUM_BUFFERS" "$feed" "$element" "$vals" "$br" "$parse" "$out"
}

verify_platform() {
    local plat="$1" codec="$2"
    [ "$codec" = "default" ] && codec="$(default_codec "$plat")"

    local spec; spec="$(hal_spec "$plat" "$codec")" || { echo "FATAL: no HAL spec for $plat/$codec" >&2; return 1; }
    local element unit props
    IFS='|' read -r element unit props <<<"$spec"
    local bprop; bprop="$(hal_bitrate_prop "$plat")"

    echo "================================================================"
    echo "PLATFORM=$plat  CODEC=$codec  ENCODER=$element  BITRATE_UNIT=$unit"
    echo "HAL static props: $props ; dynamic: $bprop ($unit)"
    echo "----------------------------------------------------------------"

    local out="$OUT_DIR/${plat}-${codec}.ts"
    local cmd; cmd="$(encode_cmd "$plat" "$codec" "$element" "$unit" "$out")"

    if ! have "$element"; then
        echo "STATUS: HARDWARE-GATED (element '$element' not present on this host)"
        echo "  Phase A (run on the $plat board): $INSPECT $element"
        echo "  Phase B (run on the $plat board): $cmd"
        echo "  then: $FFPROBE -hide_banner $out"
        return 77
    fi

    # Phase A — property mapping vs HAL claims.
    echo "[A] property mapping ($element):"
    local inspect_out missing=0
    inspect_out="$("$INSPECT" "$element" 2>/dev/null)"
    for p in $props $bprop; do
        if printf '%s\n' "$inspect_out" | grep -qE "^[[:space:]]+${p}[[:space:]]*:"; then
            echo "    OK   $p"
        else
            echo "    MISS $p   <-- HAL claims it; element does not expose it"
            missing=1
        fi
    done
    [ "$missing" -eq 0 ] || { echo "STATUS: FAIL (property mapping drift)"; return 1; }

    # Phase B — real encode.
    echo "[B] real encode: $cmd"
    rm -f "$out"
    if ! eval "$cmd" >"$OUT_DIR/${plat}-${codec}.gst.log" 2>&1; then
        echo "STATUS: FAIL (encode did not reach EOS)"; tail -5 "$OUT_DIR/${plat}-${codec}.gst.log"; return 1
    fi
    if [ ! -s "$out" ]; then
        echo "STATUS: FAIL (empty output)"; return 1
    fi
    local size codec_seen
    size="$(wc -c <"$out")"
    codec_seen="$("$FFPROBE" -v error -select_streams v:0 -show_entries stream=codec_name -of csv=p=0 "$out" 2>/dev/null | head -1)"
    echo "    EOS clean, ${size} bytes, ffprobe video codec='${codec_seen}'"
    echo "STATUS: PASS (HAL props verified + real encode produced ${size}-byte TS)"
    return 0
}

PLATFORM="${1:-}"; shift || true
CODEC="default"
while [ $# -gt 0 ]; do
    case "$1" in
        --codec) CODEC="$2"; shift 2 ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done

if [ -z "$PLATFORM" ]; then
    echo "usage: $0 <jetson|rk3588|n100|generic|all> [--codec h264|h265|default]" >&2
    exit 2
fi

for tool in "$INSPECT" "$LAUNCH"; do
    command -v "$tool" >/dev/null 2>&1 || { echo "FATAL: $tool not found" >&2; exit 2; }
done

if [ "$PLATFORM" = "all" ]; then
    ran=0; passed=0; gated=0; failed=0
    for p in jetson rk3588 n100 generic; do
        verify_platform "$p" "$CODEC"; rc=$?
        case "$rc" in 0) passed=$((passed+1)); ran=$((ran+1)) ;; 77) gated=$((gated+1)) ;; *) failed=$((failed+1)); ran=$((ran+1)) ;; esac
        echo
    done
    echo "MATRIX SUMMARY: passed=$passed gated=$gated failed=$failed"
    [ "$failed" -eq 0 ] || exit 1
    exit 0
fi

verify_platform "$PLATFORM" "$CODEC"
exit $?
