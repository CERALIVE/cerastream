#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# The release workflow executes this file directly. Reject before fetching anything.
status=0
output="$(env -i PATH=/usr/bin:/bin "$root/ci/cross/install-ceralive-srt.sh" unsupported 2>&1)" || status=$?
if [[ $status != 2 || $output != 'unsupported architecture: unsupported' ]]; then
  printf 'SRT installer entry point: unexpected exit %s: %s\n' "$status" "$output" >&2
  exit 1
fi
echo 'SRT installer entry point: PASS'
