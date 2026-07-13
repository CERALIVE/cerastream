#!/usr/bin/env bash
set -euo pipefail

: "${FAKE_GH_CACHE_INVENTORY:?FAKE_GH_CACHE_INVENTORY must be set}"
: "${FAKE_GH_CACHE_DELETE_LOG:?FAKE_GH_CACHE_DELETE_LOG must be set}"

if [[ "$1 $2" == "cache list" ]]; then
  jq . "$FAKE_GH_CACHE_INVENTORY"
  exit 0
fi

if [[ "$1 $2" == "cache delete" ]]; then
  id="$3"
  jq --argjson id "$id" 'map(select(.id != $id))' "$FAKE_GH_CACHE_INVENTORY" \
    >"$FAKE_GH_CACHE_INVENTORY.tmp"
  mv "$FAKE_GH_CACHE_INVENTORY.tmp" "$FAKE_GH_CACHE_INVENTORY"
  printf '%s\n' "$id" >>"$FAKE_GH_CACHE_DELETE_LOG"
  exit 0
fi

echo "unexpected fake gh invocation: $*" >&2
exit 1
