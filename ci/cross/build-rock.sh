#!/bin/bash
# Run only in a disposable cross container after the default GNU smoke.
set -euo pipefail
apt-get update
apt-get install -y --no-install-recommends llvm lld libgstreamer-plugins-bad1.0-dev:arm64
export RUSTUP_TOOLCHAIN=1.100.0
target=aarch64-unknown-linux-gnu
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --target "$target"
rustc -Vv
cargo -V

# Debian multiarch exposes the target sysroot at / and GCC under gcc-cross.
export CARGO_TARGET_DIR=/tmp/rock-target
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=/usr/bin/clang
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=--target=aarch64-linux-gnu -C link-arg=--sysroot=/ -C link-arg=--gcc-install-dir=/usr/lib/gcc-cross/aarch64-linux-gnu/14 -C link-arg=-fuse-ld=lld -C link-arg=-Wl,-rpath-link,/usr/lib/aarch64-linux-gnu"
export CC_aarch64_unknown_linux_gnu=/usr/bin/clang AR_aarch64_unknown_linux_gnu=/usr/bin/llvm-ar
export CFLAGS_aarch64_unknown_linux_gnu="--target=aarch64-linux-gnu --sysroot=/"
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu="--target=aarch64-linux-gnu --sysroot=/ -isystem /usr/include/aarch64-linux-gnu"
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH=
export PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu=/
test "$(pkg-config --variable=pluginsdir gstreamer-1.0)" = /usr/lib/aarch64-linux-gnu/gstreamer-1.0
pkg-config --modversion srt gstreamer-1.0 gstreamer-webrtc-1.0
features=webrtc
cargo fetch --locked --target "$target"
cargo build --offline --locked --release --target "$target" -p cerastream --bin cerastream --features "$features" -j4
binary=$CARGO_TARGET_DIR/$target/release/cerastream
file "$binary" | grep 'ARM aarch64'
readelf -d "$binary" | grep 'NEEDED.*libgstwebrtc'
qemu-aarch64-static "$binary" --version
cp "$binary" /out/cerastream
printf '%s\n' "$features" > /out/FEATURES
