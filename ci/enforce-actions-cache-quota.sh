#!/usr/bin/env bash
set -euo pipefail

: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY must be set}"

gh_bin="${GH_BIN:-gh}"
retain_bytes="${CERASTREAM_CACHE_RETAIN_BYTES:-7000000000}"
incoming_bytes="${CERASTREAM_CACHE_MAX_INCOMING_BYTES:-2000000000}"
quota_bytes="${CERASTREAM_CACHE_QUOTA_BYTES:-10000000000}"
verify_attempts="${CERASTREAM_CACHE_VERIFY_ATTEMPTS:-6}"
verify_delay_seconds="${CERASTREAM_CACHE_VERIFY_DELAY_SECONDS:-10}"

# Settings are compared as text: Bash arithmetic wraps around on long numbers. Digits are
# listed because a range like [1-6] also matches non-ASCII digits in some locales.
for value in "$retain_bytes" "$incoming_bytes" "$quota_bytes"; do
  if [[ ! "$value" =~ ^(0|[123456789][0123456789]{0,14})$ ]]; then
    echo "ERROR: cache budgets must be non-negative integers of at most 15 digits" >&2
    exit 1
  fi
done
if [[ ! "$verify_attempts" =~ ^[123456]$ || ! "$verify_delay_seconds" =~ ^([0123456789]|10)$ ]]; then
  echo "ERROR: CERASTREAM_CACHE_VERIFY_ATTEMPTS must be 1-6 and CERASTREAM_CACHE_VERIFY_DELAY_SECONDS 0-10" >&2
  exit 1
fi
if ((retain_bytes + incoming_bytes > quota_bytes)); then
  echo "ERROR: retained cache budget plus incoming release payload exceeds repository quota" >&2
  exit 1
fi

# A reply without usable sizes must never count as an empty cache.
read_inventory() {
  inventory="$($gh_bin cache list --repo "$GITHUB_REPOSITORY" --limit 10000 \
    --sort last_accessed_at --order asc \
    --json id,sizeInBytes,lastAccessedAt,key)"
  if ! inventory_bytes="$(jq -es '
    def whole: type == "number" and (tostring | test("^(0|[1-9][0-9]{0,14})$"));
    select(length == 1) | .[0]
    | select(type == "array" and all(.[]; (.id | whole) and (.sizeInBytes | whole)))
    | (map(.sizeInBytes) | add // 0) | select(whole)' <<<"$inventory")"; then
    echo "ERROR: Actions cache inventory is not a JSON array of caches with an id and a size" >&2
    exit 1
  fi
}

read_inventory
total_bytes="$inventory_bytes"
entry_count="$(jq 'length' <<<"$inventory")"
echo "Actions cache inventory: ${entry_count} entries, ${total_bytes} bytes"

evicted=0
while IFS=$'\t' read -r id size; do
  if ((total_bytes <= retain_bytes)); then
    break
  fi
  "$gh_bin" cache delete "$id" --repo "$GITHUB_REPOSITORY"
  total_bytes=$((total_bytes - size))
  evicted=$((evicted + 1))
  echo "evicted cache ${id} (${size} bytes); planned total ${total_bytes}"
done < <(jq -r 'sort_by(.lastAccessedAt)[] | [.id, .sizeInBytes] | @tsv' <<<"$inventory")

# GitHub's cache list can lag behind a deletion; with nothing evicted one read decides.
if ((evicted == 0)); then
  verify_attempts=1
fi
for ((attempt = 1; attempt <= verify_attempts; attempt++)); do
  read_inventory
  verified_total="$inventory_bytes"
  if ((evicted > 0)); then
    echo "Actions cache verification ${attempt}/${verify_attempts}: ${verified_total} bytes"
  fi
  if ((verified_total <= retain_bytes)); then
    break
  fi
  if ((attempt < verify_attempts)); then
    sleep "$verify_delay_seconds"
  fi
done
if ((verified_total > retain_bytes)); then
  echo "ERROR: Actions cache inventory remains ${verified_total} bytes after eviction" >&2
  exit 1
fi

echo "Actions cache quota enforced: ${verified_total} retained + ${incoming_bytes} incoming <= ${quota_bytes} bytes"
