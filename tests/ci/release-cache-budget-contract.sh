#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
enforce="$root/ci/enforce-release-cache-budget.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

run_enforce() {
  local fixture="$1"
  local limit="${2:-}"
  if [[ -n "$limit" ]]; then
    CERASTREAM_RELEASE_TARGET_ROOT="$fixture/target" \
      CERASTREAM_CARGO_REGISTRY_CACHE="$fixture/cargo/registry/cache" \
      CERASTREAM_CARGO_GIT_DB="$fixture/cargo/git/db" \
      CERASTREAM_RELEASE_CACHE_MAX_BYTES="$limit" bash "$enforce"
  else
    CERASTREAM_RELEASE_TARGET_ROOT="$fixture/target" \
      CERASTREAM_CARGO_REGISTRY_CACHE="$fixture/cargo/registry/cache" \
      CERASTREAM_CARGO_GIT_DB="$fixture/cargo/git/db" bash "$enforce"
  fi
}

total_bytes() {
  local fixture="$1"
  local total=0
  local path
  for path in \
    "$fixture/cargo/registry/cache" \
    "$fixture/cargo/git/db" \
    "$fixture/target/release/.fingerprint" \
    "$fixture/target/release/build" \
    "$fixture/target/release/deps" \
    "$fixture/target/gst-plugins-rs-release/release/.fingerprint" \
    "$fixture/target/gst-plugins-rs-release/release/build" \
    "$fixture/target/gst-plugins-rs-release/release/deps"; do
    if [[ -e "$path" ]]; then
      total=$((total + $(du --bytes --summarize "$path" | cut -f1)))
    fi
  done
  printf '%s\n' "$total"
}

mkdir -p "$tmp/under/cargo/registry/cache" "$tmp/under/cargo/git/db" "$tmp/under/target/release/deps"
truncate -s 600 "$tmp/under/cargo/registry/cache/crates"
truncate -s 500 "$tmp/under/cargo/git/db/repos"
truncate -s 700 "$tmp/under/target/release/deps/artifact"
run_enforce "$tmp/under" 2048
test "$(total_bytes "$tmp/under")" -le 2048
test -f "$tmp/under/target/release/deps/artifact"

mkdir -p "$tmp/target-over/cargo/registry/cache" "$tmp/target-over/cargo/git/db" "$tmp/target-over/target/release/deps"
truncate -s 600 "$tmp/target-over/cargo/registry/cache/crates"
truncate -s 500 "$tmp/target-over/cargo/git/db/repos"
truncate -s 1500 "$tmp/target-over/target/release/deps/artifact"
run_enforce "$tmp/target-over" 2048
test "$(total_bytes "$tmp/target-over")" -le 2048
test ! -e "$tmp/target-over/target/release/deps"
test -f "$tmp/target-over/cargo/registry/cache/crates"

mkdir -p "$tmp/cargo-over/cargo/registry/cache" "$tmp/cargo-over/cargo/git/db"
truncate -s 1500 "$tmp/cargo-over/cargo/registry/cache/crates"
truncate -s 1500 "$tmp/cargo-over/cargo/git/db/repos"
run_enforce "$tmp/cargo-over" 2048
test "$(total_bytes "$tmp/cargo-over")" -le 2048

mkdir -p "$tmp/default/cargo/registry/cache" "$tmp/default/target/release/deps"
truncate -s 600000000 "$tmp/default/cargo/registry/cache/crates"
truncate -s 400000001 "$tmp/default/target/release/deps/artifact"
run_enforce "$tmp/default"
test "$(total_bytes "$tmp/default")" -le 1000000000

echo "release cache budget contract: PASS"
