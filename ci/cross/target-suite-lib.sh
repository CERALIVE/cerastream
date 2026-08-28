#!/usr/bin/env bash
# Readers for ci/cross/target-suite.env — the ONE place the device target suite,
# its GLIBC floor, its GStreamer minor, and the suite-coupled gst-plugins-rs pin
# are spelled.
#
# Two reads, and they are NOT interchangeable:
#
#   target_suite_declared KEY  -> what the FILE says, read under `env -i` so an
#                                 exported override cannot mask a drifted value.
#                                 Every audit/lockstep gate MUST use this one.
#   target_suite_default  KEY  -> the file value used only as a DEFAULT: an
#                                 already-set environment variable wins, which is
#                                 how a contract test drives a script with a
#                                 deliberately wrong pin.
#
# Sourced, never executed.

target_suite_env_file() {
  printf '%s' "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/target-suite.env"
}

target_suite_declared() {
  local key="${1:?usage: target_suite_declared <KEY>}"
  local file
  file="$(target_suite_env_file)"
  env -i "PATH=${PATH}" "BASH_ENV=" bash -c '
    set -euo pipefail
    # shellcheck source=/dev/null
    . "$1"
    printf "%s" "${!2:-}"
  ' _ "${file}" "${key}"
}

target_suite_default() {
  local key="${1:?usage: target_suite_default <KEY>}"
  if [[ -n "${!key:-}" ]]; then
    printf '%s' "${!key}"
    return 0
  fi
  target_suite_declared "${key}"
}
