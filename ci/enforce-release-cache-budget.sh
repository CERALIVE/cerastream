#!/usr/bin/env bash
set -euo pipefail

target_root="${CERASTREAM_RELEASE_TARGET_ROOT:-target}"
cargo_root="${CARGO_HOME:-$HOME/.cargo}"
cargo_registry_cache="${CERASTREAM_CARGO_REGISTRY_CACHE:-$cargo_root/registry/cache}"
cargo_git_db="${CERASTREAM_CARGO_GIT_DB:-$cargo_root/git/db}"
max_bytes="${CERASTREAM_RELEASE_CACHE_MAX_BYTES:-1000000000}"

for path in "$target_root" "$cargo_registry_cache" "$cargo_git_db"; do
  if [[ -z "$path" || "$path" == "/" ]]; then
    echo "ERROR: unsafe release cache path" >&2
    exit 1
  fi
done
if [[ ! "$max_bytes" =~ ^[1-9][0-9]*$ ]]; then
  echo "ERROR: CERASTREAM_RELEASE_CACHE_MAX_BYTES must be a positive integer" >&2
  exit 1
fi

target_paths=(
  "release/.fingerprint"
  "release/build"
  "release/deps"
  "gst-plugins-rs-release/release/.fingerprint"
  "gst-plugins-rs-release/release/build"
  "gst-plugins-rs-release/release/deps"
)

measure_bytes() {
  local total=0
  local path
  for path in "$cargo_registry_cache" "$cargo_git_db"; do
    if [[ -e "$path" ]]; then
      total=$((total + $(du --bytes --summarize "$path" | cut -f1)))
    fi
  done
  for path in "${target_paths[@]}"; do
    if [[ -e "$target_root/$path" ]]; then
      total=$((total + $(du --bytes --summarize "$target_root/$path" | cut -f1)))
    fi
  done
  printf '%s\n' "$total"
}

total_bytes="$(measure_bytes)"
if ((total_bytes > max_bytes)); then
  echo "release cache payload is ${total_bytes} bytes; pruning target artifacts (limit ${max_bytes})"
  for path in "${target_paths[@]}"; do
    rm -rf "${target_root:?}/$path"
  done
  total_bytes="$(measure_bytes)"
fi

if ((total_bytes > max_bytes)); then
  echo "release Cargo stores are ${total_bytes} bytes; pruning stores (limit ${max_bytes})"
  rm -rf "${cargo_registry_cache:?}" "${cargo_git_db:?}"
  total_bytes="$(measure_bytes)"
fi

if ((total_bytes > max_bytes)); then
  echo "ERROR: release cache payload remains ${total_bytes} bytes after pruning" >&2
  exit 1
fi

echo "release cache payload is ${total_bytes} bytes (limit ${max_bytes})"
