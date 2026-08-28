#!/usr/bin/env bash
set -euo pipefail
# The gst-plugins-rs pin has exactly ONE home: ci/cross/target-suite.env.
#
# It lives there rather than in a workflow `env:` block because it is SUITE-COUPLED,
# not independently chosen: the bundled `libgstfallbackswitch.so` links the target
# suite's GStreamer, so an ABI-mismatched plugin is what a drifted pin ships. This
# gate therefore checks two different things:
#
#   1. COUPLING — the tag's minor must equal GST_RUNTIME_MINOR, so a suite flip that
#      forgets to move the plugin tag (or vice versa) fails the build instead of
#      producing a bookworm plugin for a trixie image.
#   2. SINGLE SOURCE — no workflow or ci/ script may re-spell the tag or the commit
#      as a literal. A second spelling is the drift this file used to police AFTER
#      the fact by diffing two copies; there is now nothing to diff.
#
# Scope note: tests/ci/gst-plugins-rs-checkout-contract.sh creates a scratch git tag
# whose NAME happens to look like a pin. It is a fixture in a temp repo, never a pin,
# and is deliberately outside the scan below.

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "${script_dir}/.." && pwd)"
# shellcheck source=ci/cross/target-suite-lib.sh
source "${script_dir}/cross/target-suite-lib.sh"

suite="$(target_suite_declared TARGET_SUITE)"
runtime_minor="$(target_suite_declared GST_RUNTIME_MINOR)"
rev="$(target_suite_declared GST_PLUGINS_RS_REV)"
commit="$(target_suite_declared GST_PLUGINS_RS_COMMIT)"

failures=()

for pair in "TARGET_SUITE:${suite}" "GST_RUNTIME_MINOR:${runtime_minor}" \
  "GST_PLUGINS_RS_REV:${rev}" "GST_PLUGINS_RS_COMMIT:${commit}"; do
  [[ -n "${pair#*:}" ]] || failures+=("ci/cross/target-suite.env does not declare ${pair%%:*}")
done

if [[ ! "${rev}" =~ ^[A-Za-z0-9._-]+$ ]]; then
  failures+=("GST_PLUGINS_RS_REV is not a safe ref name: ${rev}")
fi
if [[ ! "${commit}" =~ ^[0-9a-f]{40}$ ]]; then
  failures+=("GST_PLUGINS_RS_COMMIT must be a full lowercase commit SHA: ${commit}")
fi
if [[ "${rev}" != "gstreamer-${runtime_minor}."* ]]; then
  failures+=("suite coupling broken: ${suite} runs GStreamer ${runtime_minor} but the plugin pin is ${rev}")
fi

scan_roots=("${repo_root}/.github/workflows" "${repo_root}/ci")
scan_files=()
while IFS= read -r -d '' file; do
  [[ "${file}" == "${script_dir}/cross/target-suite.env" ]] && continue
  scan_files+=("${file}")
done < <(find "${scan_roots[@]}" -type f -print0)

for file in "${scan_files[@]}"; do
  while IFS= read -r line; do
    [[ -z "${line}" ]] && continue
    tag="${line#*:}"
    [[ "${tag}" == "${rev}" ]] && continue
    failures+=("${file#"${repo_root}"/}:${line%%:*}: gst-plugins-rs tag literal '${tag}' disagrees with ci/cross/target-suite.env (${rev})")
  done < <(grep -noE 'gstreamer-[0-9]+\.[0-9]+\.[0-9]+' "${file}" || true)

  while IFS= read -r line; do
    [[ -z "${line}" ]] && continue
    sha="$(grep -oE '\b[0-9a-f]{40}\b' <<<"${line#*:}" | head -1)"
    [[ -z "${sha}" || "${sha}" == "${commit}" ]] && continue
    failures+=("${file#"${repo_root}"/}:${line%%:*}: gst-plugins-rs commit literal '${sha}' disagrees with ci/cross/target-suite.env (${commit})")
  done < <(grep -niE 'gst[-_]plugins[-_]rs' "${file}" | grep -E '\b[0-9a-f]{40}\b' || true)
done

if ((${#failures[@]} > 0)); then
  printf 'gst-plugins-rs pin contract failed:\n' >&2
  printf ' - %s\n' "${failures[@]}" >&2
  exit 1
fi

printf 'gst-plugins-rs pin: %s @ %s (single source: ci/cross/target-suite.env; %s / GStreamer %s)\n' \
  "${rev}" "${commit}" "${suite}" "${runtime_minor}"
