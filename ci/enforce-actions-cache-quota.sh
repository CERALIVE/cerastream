#!/usr/bin/env bash
set -euo pipefail

: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY must be set}"

gh_bin="${GH_BIN:-gh}"
retain_bytes="${CERASTREAM_CACHE_RETAIN_BYTES:-7000000000}"
incoming_bytes="${CERASTREAM_CACHE_MAX_INCOMING_BYTES:-2000000000}"
quota_bytes="${CERASTREAM_CACHE_QUOTA_BYTES:-10000000000}"

for value in "$retain_bytes" "$incoming_bytes" "$quota_bytes"; do
  if [[ ! "$value" =~ ^[0-9]+$ ]]; then
    echo "ERROR: cache budgets must be non-negative integers" >&2
    exit 1
  fi
done
if ((retain_bytes + incoming_bytes > quota_bytes)); then
  echo "ERROR: retained cache budget plus incoming release payload exceeds repository quota" >&2
  exit 1
fi

inventory="$($gh_bin cache list --repo "$GITHUB_REPOSITORY" --limit 10000 \
  --sort last_accessed_at --order asc \
  --json id,sizeInBytes,lastAccessedAt,key)"
total_bytes="$(jq '[.[].sizeInBytes] | add // 0' <<<"$inventory")"
entry_count="$(jq 'length' <<<"$inventory")"
echo "Actions cache inventory: ${entry_count} entries, ${total_bytes} bytes"

while IFS=$'\t' read -r id size; do
  if ((total_bytes <= retain_bytes)); then
    break
  fi
  "$gh_bin" cache delete "$id" --repo "$GITHUB_REPOSITORY"
  total_bytes=$((total_bytes - size))
  echo "evicted cache ${id} (${size} bytes); planned total ${total_bytes}"
done < <(jq -r 'sort_by(.lastAccessedAt)[] | [.id, .sizeInBytes] | @tsv' <<<"$inventory")

verified_inventory="$($gh_bin cache list --repo "$GITHUB_REPOSITORY" --limit 10000 \
  --sort last_accessed_at --order asc \
  --json id,sizeInBytes,lastAccessedAt,key)"
verified_total="$(jq '[.[].sizeInBytes] | add // 0' <<<"$verified_inventory")"
if ((verified_total > retain_bytes)); then
  echo "ERROR: Actions cache inventory remains ${verified_total} bytes after eviction" >&2
  exit 1
fi

echo "Actions cache quota enforced: ${verified_total} retained + ${incoming_bytes} incoming <= ${quota_bytes} bytes"
