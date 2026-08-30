#!/usr/bin/env bash
# Build the aarch64 cross-compile sysroot image against the DECLARED target suite.
#
# This exists so the suite has exactly one spelling. Dockerfile.aarch64 cannot read
# ci/cross/target-suite.env in its FROM line, so the suite has to arrive as a build
# ARG; making that the only supported way to build the image keeps a literal from
# creeping back into a workflow.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=ci/cross/target-suite-lib.sh
source "${here}/target-suite-lib.sh"

suite="$(target_suite_declared TARGET_SUITE)"
[[ -n "${suite}" ]] || {
  echo "ERROR: ci/cross/target-suite.env declares no TARGET_SUITE" >&2
  exit 1
}

tag="${CROSS_IMAGE_TAG:-cerastream-cross-aarch64}"
echo "building ${tag} on debian:${suite}-slim (suite from ci/cross/target-suite.env)"

docker "${DOCKER_BUILD_CMD:-buildx}" build --load \
  --tag "${tag}" \
  --build-arg "TARGET_SUITE=${suite}" \
  "$@" \
  -f "${here}/Dockerfile.aarch64" "${here}"
