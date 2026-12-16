#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=ci/cross/ceralive-srt.env
source "${root}/ci/cross/ceralive-srt.env"

[[ "${CERALIVE_SRT_TAG}" == "srt-v${CERALIVE_SRT_VERSION}" ]]
[[ "${CERALIVE_SRT_REVISION}" =~ ^[0-9a-f]{40}$ ]]
[[ "${CERALIVE_SRT_SHA256_AMD64}" =~ ^[0-9a-f]{64}$ ]]
[[ "${CERALIVE_SRT_SHA256_ARM64}" =~ ^[0-9a-f]{64}$ ]]

# Packaging and smoke also bind ARCH. Only the installer's own binding counts.
if ! awk '
  /^  [^ ]/ { build = ($0 == "  build:") }
  build && /^      - / { env = arch = 0 }
  build && $0 == "        env:" { env = 1 }
  build && env && $0 == "          ARCH: ${{ matrix.arch }}" { arch = 1 }
  build && arch && $0 == "        run: ci/cross/install-ceralive-srt.sh \"${ARCH}\"" { found = 1 }
  END { exit !found }
' "${root}/.github/workflows/publish-release.yml"; then
  echo 'SRT installer must use the matrix architecture via ARCH' >&2
  exit 1
fi
grep -Fq './install-ceralive-srt.sh arm64' "${root}/ci/cross/Dockerfile.aarch64"
# shellcheck disable=SC2016
target_pkg_config='PKG_CONFIG_LIBDIR="/usr/lib/${multiarch}/pkgconfig:/usr/share/pkgconfig"'
grep -Fq "${target_pkg_config}" "${root}/ci/cross/install-ceralive-srt.sh"
grep -Fq 'libgnutls28-dev' "${root}/.github/workflows/publish-release.yml"
grep -Fq 'libgnutls28-dev:arm64' "${root}/ci/cross/Dockerfile.aarch64"
if grep -Fq 'libsrt-gnutls-dev' "${root}/.github/workflows/publish-release.yml"; then
  echo "release workflow must not install Debian libsrt development packages" >&2
  exit 1
fi
if grep -Fq 'libsrt-gnutls-dev:arm64' "${root}/ci/cross/Dockerfile.aarch64"; then
  echo "cross image must not install Debian libsrt development packages" >&2
  exit 1
fi
grep -Fq -- '--depends "libsrt1.5-ceralive"' "${root}/.github/workflows/publish-release.yml"

if git -C "${root}" grep -nE '(\.\./)+srt(/|$)' -- ':!ci/cross/verify-srt-provenance.sh'; then
  echo "tracked sibling SRT path reference found" >&2
  exit 1
fi

echo "CeraLive SRT build provenance contract passed"
