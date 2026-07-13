#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
enforce="$root/ci/enforce-actions-cache-quota.sh"
fake_gh="$root/tests/ci/fake-gh-cache.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

inventory="$tmp/inventory.json"
deletions="$tmp/deletions"
printf '%s\n' '[
  {"id": 101, "sizeInBytes": 4000000000, "lastAccessedAt": "2026-07-01T00:00:00Z", "key": "oldest"},
  {"id": 102, "sizeInBytes": 3000000000, "lastAccessedAt": "2026-07-02T00:00:00Z", "key": "middle"},
  {"id": 103, "sizeInBytes": 2000000000, "lastAccessedAt": "2026-07-03T00:00:00Z", "key": "newest"}
]' >"$inventory"
: >"$deletions"

FAKE_GH_CACHE_INVENTORY="$inventory" \
FAKE_GH_CACHE_DELETE_LOG="$deletions" \
GH_BIN="$fake_gh" \
GITHUB_REPOSITORY="CERALIVE/cerastream" \
CERASTREAM_CACHE_RETAIN_BYTES=5000000000 \
CERASTREAM_CACHE_MAX_INCOMING_BYTES=2000000000 \
CERASTREAM_CACHE_QUOTA_BYTES=10000000000 bash "$enforce"

test "$(jq '[.[].sizeInBytes] | add // 0' "$inventory")" -le 5000000000
test "$(<"$deletions")" = "101"

if FAKE_GH_CACHE_INVENTORY="$inventory" \
  FAKE_GH_CACHE_DELETE_LOG="$deletions" \
  GH_BIN="$fake_gh" \
  GITHUB_REPOSITORY="CERALIVE/cerastream" \
  CERASTREAM_CACHE_RETAIN_BYTES=9000000000 \
  CERASTREAM_CACHE_MAX_INCOMING_BYTES=2000000000 \
  CERASTREAM_CACHE_QUOTA_BYTES=10000000000 bash "$enforce" >/dev/null 2>&1; then
  echo "expected unsafe retained plus incoming budget to fail" >&2
  exit 1
fi

echo "actions cache quota contract: PASS"
