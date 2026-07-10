#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=ci/cross/ceralive-srt.env
source "${here}/ceralive-srt.env"

arch="${1:?usage: install-ceralive-srt.sh <amd64|arm64>}"
case "${arch}" in
  amd64)
    expected_sha="${CERALIVE_SRT_SHA256_AMD64}"
    multiarch="x86_64-linux-gnu"
    ;;
  arm64)
    expected_sha="${CERALIVE_SRT_SHA256_ARM64}"
    multiarch="aarch64-linux-gnu"
    ;;
  *) echo "unsupported architecture: ${arch}" >&2; exit 2 ;;
esac

srt_pkg_config() {
  PKG_CONFIG_LIBDIR="/usr/lib/${multiarch}/pkgconfig:/usr/share/pkgconfig" \
    PKG_CONFIG_SYSROOT_DIR=/ pkg-config "$@"
}

resolved_revision="$(git ls-remote --refs "${CERALIVE_SRT_REPOSITORY}" "refs/tags/${CERALIVE_SRT_TAG}" | awk '{print $1}')"
[[ "${resolved_revision}" == "${CERALIVE_SRT_REVISION}" ]] || {
  echo "CeraLive SRT tag drift: expected ${CERALIVE_SRT_REVISION}, got ${resolved_revision:-missing}" >&2
  exit 1
}

tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT
encoded_tag="${CERALIVE_SRT_TAG//+/%2B}"
encoded_version="${CERALIVE_SRT_VERSION//+/%2B}"
deb="${tmp}/libsrt1.5-ceralive_${CERALIVE_SRT_VERSION}_${arch}.deb"
url="https://github.com/CERALIVE/srt/releases/download/${encoded_tag}/libsrt1.5-ceralive_${encoded_version}_${arch}.deb"
curl -fsSL --retry 3 -o "${deb}" "${url}"
actual_sha="$(sha256sum "${deb}" | awk '{print $1}')"
[[ "${actual_sha}" == "${expected_sha}" ]] || {
  echo "CeraLive SRT package checksum drift for ${arch}" >&2
  exit 1
}

if (( EUID == 0 )); then
  apt-get install -y --no-install-recommends "${deb}"
else
  sudo apt-get install -y --no-install-recommends "${deb}"
fi

[[ "$(dpkg-query -W -f='${Version}' libsrt1.5-ceralive)" == "${CERALIVE_SRT_VERSION}" ]]
[[ "$(dpkg-query -W -f='${Architecture}' libsrt1.5-ceralive)" == "${arch}" ]]
[[ "$(srt_pkg_config --modversion srt)" == "1.5.5" ]]
test -f /usr/include/srt/srt.h
runtime="$(readlink -f "$(srt_pkg_config --variable=libdir srt)/libsrt.so.1.5")"
dpkg-query -S "${runtime}" | grep -Fq 'libsrt1.5-ceralive:'

printf 'CeraLive SRT provenance: tag=%s revision=%s package=%s sha256=%s pkg-config=%s runtime=%s\n' \
  "${CERALIVE_SRT_TAG}" "${CERALIVE_SRT_REVISION}" "${CERALIVE_SRT_VERSION}" \
  "${actual_sha}" "$(srt_pkg_config --modversion srt)" "${runtime}"
