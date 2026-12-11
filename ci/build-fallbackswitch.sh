#!/usr/bin/env bash
set -euo pipefail

# Builds the gst-plugins-rs `fallbackswitch` plugin from the pinned revision.
# The live program graph requires `fallbackswitch` and there is no distro package
# for it on Ubuntu, so CI builds the .so from source. Used by both the `rust` gate
# and the `boot-parity-generic` job — keep the single source of truth here so the
# pinned revision and build flags can never drift between the two callers.
#
# The pinned revision is READ, not repeated: it defaults from ci/cross/target-suite.env
# (the one suite-coupled pin — the fallbackswitch .so links the target suite's
# GStreamer, so tag and suite move together). An already-set environment variable
# still wins, which is what lets a contract test drive a deliberately wrong pin.
# Appends GST_PLUGIN_PATH to $GITHUB_ENV so later steps in the same job load the
# freshly built element. The target dir matches the `actions/cache` path in ci.yml
# so a warm cache makes the rebuild incremental.

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -z "${GST_PLUGINS_RS_REV:-}" || -z "${GST_PLUGINS_RS_COMMIT:-}" ]]; then
  # shellcheck source=ci/cross/target-suite-lib.sh
  source "${here}/cross/target-suite-lib.sh"
  GST_PLUGINS_RS_REV="$(target_suite_default GST_PLUGINS_RS_REV)"
  GST_PLUGINS_RS_COMMIT="$(target_suite_default GST_PLUGINS_RS_COMMIT)"
fi

: "${GST_PLUGINS_RS_REV:?GST_PLUGINS_RS_REV must be set}"
: "${GST_PLUGINS_RS_COMMIT:?GST_PLUGINS_RS_COMMIT must be set}"
: "${GITHUB_ENV:?GITHUB_ENV must be set (this script runs inside GitHub Actions)}"

src_dir="${GST_PLUGINS_RS_SRC_DIR:-/tmp/gst-plugins-rs}"
target_dir="${GST_PLUGINS_RS_TARGET_DIR:-/tmp/gst-plugins-rs-target}"

# The build cache does not contain the checkout, so even a warm runner can hit a transient
# GitLab 500, 502, 503 or 504. Every other failure (4xx, auth, DNS, missing tag) fails at once.
for attempt in 1 2 3; do
  if clone_log="$(LC_ALL=C git clone --depth 1 --branch "${GST_PLUGINS_RS_REV}" \
    https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs.git "${src_dir}" 2>&1)"; then
    printf '%s\n' "$clone_log"
    break
  else
    clone_status=$?
  fi
  printf '%s\n' "$clone_log" >&2
  if [[ "$attempt" == 3 || ! "$clone_log" =~ The\ requested\ URL\ returned\ error:\ (500|502|503|504)($|[[:space:]]) ]]; then
    exit "$clone_status"
  fi
  delay=$((attempt * 2))
  printf 'Retrying gst-plugins-rs clone in %s s after HTTP %s (attempt %s/3 failed)\n' \
    "$delay" "${BASH_REMATCH[1]}" "$attempt" >&2
  sleep "$delay"
done
actual_commit="$(git -C "${src_dir}" rev-parse HEAD)"
if [[ "$actual_commit" != "$GST_PLUGINS_RS_COMMIT" ]]; then
  echo "ERROR: gst-plugins-rs ${GST_PLUGINS_RS_REV} resolved to ${actual_commit}, expected ${GST_PLUGINS_RS_COMMIT}" >&2
  exit 1
fi

# Unset RUSTFLAGS so the -D warnings injected by setup-rust-toolchain does not
# fail on pre-existing lint warnings in the upstream gst-plugins-rs source tree.
# This is third-party code at a pinned revision; we do not control its lint state.
RUSTFLAGS="" cargo build --release -p gst-plugin-fallbackswitch \
  --manifest-path "${src_dir}/Cargo.toml" \
  --target-dir "${target_dir}"

echo "GST_PLUGIN_PATH=${target_dir}/release" >> "${GITHUB_ENV}"

# Fail closed: the element must actually load, so e2e coverage cannot silently vanish.
GST_PLUGIN_PATH="${target_dir}/release" gst-inspect-1.0 fallbackswitch >/dev/null
