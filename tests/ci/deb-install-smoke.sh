#!/usr/bin/env bash
# Install a release .deb into an empty target-suite userspace and run the two
# entrypoints which require both the engine's dynamic dependencies and its bundled
# GStreamer plugin to load.
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "usage: $0 <cerastream.deb>" >&2
  exit 2
fi

deb="$(realpath "$1")"
[[ -f "${deb}" ]] || { echo "missing .deb: ${deb}" >&2; exit 2; }

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=ci/cross/target-suite-lib.sh
source "${repo_root}/ci/cross/target-suite-lib.sh"
# The suite is READ, never spelled here. This script installs a package whose
# libc6 floor is the suite's own, so a literal container image is a second
# spelling that silently becomes the wrong suite at the next flip — the trixie
# flip left a bookworm literal behind and the package correctly refused to
# configure against glibc 2.36.
suite="$(target_suite_declared TARGET_SUITE)"
arch="$(dpkg-deb -f "${deb}" Architecture)"
case "${arch}" in
  amd64) platform="linux/amd64" ;;
  arm64) platform="linux/arm64" ;;
  *) echo "unsupported package architecture: ${arch}" >&2; exit 2 ;;
esac

# The release build is a native-arch matrix, so the smoke must use the same native
# architecture rather than relying on an emulator's loader behavior.
docker run --rm --platform="${platform}" \
  --mount "type=bind,src=${deb},dst=/tmp/cerastream.deb,readonly" \
  --mount "type=bind,src=${repo_root},dst=/repo,readonly" \
  "debian:${suite}-slim" \
  /bin/bash -euc '
    export DEBIAN_FRONTEND=noninteractive
    apt-get -qq update

    # Only packages available from the target suite are resolved here. The SRT
    # runtime is installed from its checksum-pinned first-party release below.
    apt-get -qq -f install -y --no-install-recommends \
      ca-certificates curl git pkg-config \
      libgstreamer1.0-0 libgstreamer-plugins-base1.0-0 \
      gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
      gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly \
      gstreamer1.0-nice gstreamer1.0-tools >/dev/null

    # Reuse the immutable release tag, revision and checksum verifier.
    /repo/ci/cross/install-ceralive-srt.sh "${0}" >/dev/null
    echo "pinned CeraLive SRT runtime installed"

    # These are the only first-party dependencies absent from the target suite.
    # SRT is installed above from its pinned artifact; the UVC source is irrelevant
    # to the load-only checks. Every Debian dependency remains enforced by apt.
    dpkg --ignore-depends=libsrt1.5-ceralive,gstreamer1.0-libuvch264src -i /tmp/cerastream.deb

    dpkg-query -W -f="\${db:Status-Status} \${Version} \${Architecture}\\n" cerastream
    cerastream --version
    GST_REGISTRY_1_0=/tmp/gst-registry.bin gst-inspect-1.0 fallbackswitch >/dev/null
    echo "gst-inspect-1.0 fallbackswitch: available"
    GST_REGISTRY_1_0=/tmp/gst-registry.bin gst-inspect-1.0 interaudiosrc >/dev/null
    GST_REGISTRY_1_0=/tmp/gst-registry.bin gst-inspect-1.0 interaudiosink >/dev/null
    echo "gst-inspect-1.0 interaudiosrc/interaudiosink: available"
  ' "${arch}"
