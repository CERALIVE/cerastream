#!/usr/bin/env bash
set -euo pipefail
root="$(realpath "$(dirname "$0")/..")"
scratch="$(mktemp -d /tmp/cerastream-sidecar.XXXXXX)"
pw_pid=''
wp_pid=''
cleanup() {
    if [[ -n "$wp_pid" ]]; then kill "$wp_pid"; wait "$wp_pid" || :; fi
    if [[ -n "$pw_pid" ]]; then kill "$pw_pid"; wait "$pw_pid" || :; fi
    rm -rf "$scratch"
}
trap cleanup EXIT
export PIPEWIRE_RUNTIME_DIR="$scratch" PIPEWIRE_REMOTE=sidecar-test
export XDG_STATE_HOME="$scratch/state"
pipewire -c "$root/tests/fixtures/pipewire-sidecar.conf" >"$scratch/pipewire.log" 2>&1 &
pw_pid=$!
sleep 1
wireplumber -p policy >"$scratch/wireplumber.log" 2>&1 &
wp_pid=$!
sleep 1
kill -0 "$pw_pid" "$wp_pid"
cargo test --manifest-path "$root/Cargo.toml" -p cerastream --bin cerastream \
    private_pipewire_meter -- --ignored --nocapture
