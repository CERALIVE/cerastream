#!/usr/bin/env bash
# GStreamer element availability gate for cerastream's transport + capture paths.
#
# Prints a per-element table and fails CLOSED: if any REQUIRED element (the RTMP egress
# remux chain + switching/program-audio elements) is missing, the script exits non-zero
# and names every missing element. REPORT-ONLY rows (SRT-ingest source, platform video
# encoders, AAC encoders) never change the exit code on their own — they are the
# availability matrix whose gaps feed Task 37's per-platform .deb `Depends`.
#
# Fail-closed proof:  GST_PLUGIN_SYSTEM_PATH= ./check-gst-plugins.sh  hides all plugins,
# so even rtmp2sink disappears and the script exits non-zero listing everything missing.
#
# Usage: tests/check-gst-plugins.sh
set -u

INSPECT="${GST_INSPECT:-gst-inspect-1.0}"

if ! command -v "$INSPECT" >/dev/null 2>&1; then
    echo "FATAL: $INSPECT not found on PATH — cannot probe GStreamer elements" >&2
    exit 2
fi

# element|group|tier   (tier: required = fail-closed, optional = report-only matrix)
ELEMENTS=(
    "rtmp2sink|rtmp-egress|required"
    "flvmux|rtmp-egress|required"
    "tsdemux|rtmp-egress|required"
    "h264parse|rtmp-egress|required"
    "aacparse|rtmp-egress|required"
    "appsrc|rtmp-egress|required"
    "queue|rtmp-egress|required"
    "fallbackswitch|switching|required"
    "interaudiosrc|audio-bridge|required"
    "interaudiosink|audio-bridge|required"
    "audiomixer|program-audio|required"
    "volume|program-audio|required"
    "srtsrc|srt-ingest|optional"
    "x264enc|encode-video|optional"
    "nvv4l2h264enc|encode-video|optional"
    "v4l2h264enc|encode-video|optional"
    "vaapih264enc|encode-video|optional"
    "avenc_aac|encode-audio|optional"
    "voaacenc|encode-audio|optional"
    "faac|encode-audio|optional"
    "fdkaacenc|encode-audio|optional"
)

have() { "$INSPECT" "$1" >/dev/null 2>&1; }

missing_required=()
missing_optional=()

printf '%-16s %-13s %-10s %s\n' "ELEMENT" "GROUP" "TIER" "STATUS"
printf '%-16s %-13s %-10s %s\n' "----------------" "-------------" "----------" "-------"

for row in "${ELEMENTS[@]}"; do
    IFS='|' read -r el group tier <<<"$row"
    if have "$el"; then
        status="OK"
    else
        status="MISSING"
        if [ "$tier" = "required" ]; then
            missing_required+=("$el")
        else
            missing_optional+=("$el")
        fi
    fi
    printf '%-16s %-13s %-10s %s\n' "$el" "$group" "$tier" "$status"
done

echo
if [ "${#missing_optional[@]}" -gt 0 ]; then
    echo "MATRIX GAPS (report-only — feed Task 37 .deb Depends): ${missing_optional[*]}"
fi

if [ "${#missing_required[@]}" -gt 0 ]; then
    echo "FAIL: missing REQUIRED elements: ${missing_required[*]}" >&2
    exit 1
fi

echo "OK: all required GStreamer elements present"
exit 0
