#!/usr/bin/env bash
set -euo pipefail

: "${FAKE_GH_CACHE_INVENTORY:?FAKE_GH_CACHE_INVENTORY must be set}"
: "${FAKE_GH_CACHE_DELETE_LOG:?FAKE_GH_CACHE_DELETE_LOG must be set}"

printf '%s\n' "$1 $2" >>"$FAKE_GH_CACHE_INVENTORY.calls"

# Optional: list reads that still show what the first deletion found (a lagging list), and
# raw replies for the first read and for every read after it.
stale_reads="${FAKE_GH_CACHE_STALE_READS:-0}"
stale="$FAKE_GH_CACHE_INVENTORY.stale"
stale_log="$FAKE_GH_CACHE_INVENTORY.stale-reads"

if [[ "$1 $2" == "cache list" ]]; then
  reads="$(grep -cx 'cache list' "$FAKE_GH_CACHE_INVENTORY.calls")"
  if [[ -f "$stale" ]] && (($(wc -l <"$stale_log") < stale_reads)); then
    printf 'stale\n' >>"$stale_log"
    jq . "$stale"
  elif ((reads == 1)) && [[ -n "${FAKE_GH_CACHE_FIRST_REPLY+set}" ]]; then
    printf '%s' "$FAKE_GH_CACHE_FIRST_REPLY"
  elif ((reads > 1)) && [[ -n "${FAKE_GH_CACHE_LATER_REPLY+set}" ]]; then
    printf '%s' "$FAKE_GH_CACHE_LATER_REPLY"
    exit "${FAKE_GH_CACHE_LATER_STATUS:-0}"
  else
    jq . "$FAKE_GH_CACHE_INVENTORY"
  fi
  exit 0
fi

if [[ "$1 $2" == "cache delete" ]]; then
  id="$3"
  if [[ ! -f "$stale" ]]; then
    cp "$FAKE_GH_CACHE_INVENTORY" "$stale"
    : >"$stale_log"
  fi
  jq --argjson id "$id" 'map(select(.id != $id))' "$FAKE_GH_CACHE_INVENTORY" \
    >"$FAKE_GH_CACHE_INVENTORY.tmp"
  mv "$FAKE_GH_CACHE_INVENTORY.tmp" "$FAKE_GH_CACHE_INVENTORY"
  printf '%s\n' "$id" >>"$FAKE_GH_CACHE_DELETE_LOG"
  exit 0
fi

echo "unexpected fake gh invocation: $*" >&2
exit 1
