#!/usr/bin/env bash
# Cross-compile the cerastream workspace for aarch64-unknown-linux-gnu against the
# Debian arm64 sysroot baked into ci/cross/Dockerfile.aarch64 (Task 35).
#
# Run INSIDE the cross image, with the repo bind-mounted at the working dir:
#   docker run --rm -v "$PWD":/src -w /src cerastream-cross-aarch64 ci/cross/build-cross.sh
#
# It pins the cross env (linker, cross-aware pkg-config, bindgen target), builds the
# whole workspace `--release --locked`, then ASSERTS the produced `cerastream`
# binary is an ARM aarch64 ELF and fails closed if it is not.
set -euo pipefail

TARGET="${TARGET:-aarch64-unknown-linux-gnu}"
ARCH_TRIPLE="${ARCH_TRIPLE:-aarch64-linux-gnu}"

# Cross linker: the Debian multiarch GNU cross gcc finds :arm64 libs under
# /usr/lib/aarch64-linux-gnu, so libsrt (-lsrt) and the GStreamer libs link.
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="${ARCH_TRIPLE}-gcc"

# pkg-config must resolve the arm64 .pc files (gstreamer-1.0, gstreamer-app-1.0,
# srt), NOT the host amd64 ones. PKG_CONFIG_LIBDIR replaces the default search
# path entirely so a stray host .pc can never leak into the cross link line.
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_LIBDIR="/usr/lib/${ARCH_TRIPLE}/pkgconfig:/usr/share/pkgconfig"
export PKG_CONFIG_SYSROOT_DIR=/

# bindgen parses the system srt.h with the host clang; pin the arm64 target so the
# generated SRT_TRACEBSTATS (CBytePerfMon) layout matches the aarch64 runtime ABI
# (the whole reason ADR-0001 binds the system header instead of a published crate).
export BINDGEN_EXTRA_CLANG_ARGS="--target=${ARCH_TRIPLE} -I/usr/include/${ARCH_TRIPLE} ${BINDGEN_EXTRA_CLANG_ARGS:-}"

echo "=== cross env ==="
echo "  TARGET=${TARGET}"
echo "  linker=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER}"
echo "  PKG_CONFIG_LIBDIR=${PKG_CONFIG_LIBDIR}"
echo "  srt=$(pkg-config --modversion srt)  gstreamer-1.0=$(pkg-config --modversion gstreamer-1.0)"
echo "  srt-package=$(dpkg-query -W -f='${Package} ${Version} ${Architecture}' libsrt1.5-ceralive)"
echo

cargo build --locked --workspace --target "${TARGET}" --release "$@"

BIN="target/${TARGET}/release/cerastream"
echo
echo "=== file ${BIN} ==="
file "${BIN}"
if ! file "${BIN}" | grep -q "ARM aarch64"; then
    echo "FAIL: ${BIN} is not an ARM aarch64 ELF" >&2
    exit 1
fi
echo "OK: cerastream cross-compiled to ${TARGET} (ARM aarch64)"
