# aarch64 cross-compile sysroot

Reproducible cross-compilation of the cerastream workspace for the device target
(`aarch64-unknown-linux-gnu`: RK3588 arm64; Jetson is DEFERRED — not currently planned), filling the Task 16
CI stub. See [`../../docs/notes/hardware-validation.md`](../../docs/notes/hardware-validation.md)
for the per-platform validation matrix this build feeds.

## Why a sysroot is needed (not just `cargo check --target`)

The crates link the **system** GStreamer (`pkg-config gstreamer-1.0`, gstreamer-rs
0.25) and the pinned **CeraLive SRT** package (`pkg-config srt` + a hand-rolled `bindgen` FFI,
ADR-0001). A bare `cargo check --target aarch64-unknown-linux-gnu` therefore fails
the moment `build.rs`/`system-deps` probe pkg-config: there is no arm64 GStreamer
or libsrt on an amd64 host. Cross-compiling needs:

1. the GNU **cross linker** (`gcc-aarch64-linux-gnu`), and
2. an **arm64 sysroot** carrying GStreamer development files plus the checksum-pinned
   `libsrt1.5-ceralive` package (headers, `.so`, and `.pc` files).

The sysroot also carries ARM64 GnuTLS development metadata. The first-party SRT
package owns the SRT headers and library, while its `srt.pc` declares GnuTLS and
Nettle as private link requirements that pkg-config must resolve.

[`Dockerfile.aarch64`](Dockerfile.aarch64) bakes exactly that, once, so the build
is bit-for-bit reproducible on any host and in CI with no host assumptions.

## Why the declared target suite

The device image rootfs is whatever [`target-suite.env`](target-suite.env) declares —
**Debian trixie** (Debian 13, `VERSION_ID=13`) as of the trixie release.
Cross-compiling against that suite's arm64 GStreamer and the exact CeraLive SRT
release package used on-device prevents header/runtime ABI drift. The suite is never
spelled a second time: a Dockerfile cannot read a file in its `FROM`, so
[`build-image.sh`](build-image.sh) reads it and passes it as the `TARGET_SUITE` build
ARG, and that script is the only supported way to build the image.

[`ceralive-srt.env`](ceralive-srt.env) pins the CERALIVE/srt tag, immutable commit,
and per-architecture package checksums. [`install-ceralive-srt.sh`](install-ceralive-srt.sh)
verifies the tag target and package digest before installation. The release workflow
uses the same installer, so native release and cross builds share one provenance source.
Run `bash tests/ci/srt-provenance-contract.sh` from the repository root with
`python3-yaml` installed. The verifier parses the release workflow and checks that
the single SRT install command uses quoted `"${ARCH}"` and binds `ARCH` to
`${{ matrix.arch }}` in that same step. PR CI and the release build install the
parser as a build tool, not a device dependency.

[`target-suite.env`](target-suite.env) is the single source for the device Debian suite,
its GLIBC floor, its GStreamer runtime minor, and the suite-coupled `gst-plugins-rs` pin.
[`../check-glibc-floor.sh`](../check-glibc-floor.sh) checks one or more release ELFs and
fails if any versioned GLIBC import exceeds that floor;
[`../check-gst-rev.sh`](../check-gst-rev.sh) fails if the plugin tag's minor and
`GST_RUNTIME_MINOR` disagree, or if any workflow or `ci/` script re-spells the pin as a
literal. Read the file from shell through
[`target-suite-lib.sh`](target-suite-lib.sh): `target_suite_declared KEY` for the
FILE's value (an audit/lockstep read, taken under `env -i` so an exported override
cannot mask drift) and `target_suite_default KEY` where an already-set environment
variable should win (how a contract test drives a script with a deliberately wrong pin).

## The RELEASE build runs in the target suite too

The suite-parity argument above is not specific to cross-compiling — it applies to
any host whose userland differs from the device's, and the **native** release lanes were
the one place that ignored it. `ubuntu-latest` is 24.04 (glibc 2.39) and the device is
on a different suite, so a natively-linked engine imported symbols the device could not
resolve.

[`../../.github/workflows/publish-release.yml`](../../.github/workflows/publish-release.yml)
therefore runs its `build` matrix inside `debian:${TARGET_SUITE}-slim`. The suite reaches
`container:` through a small `resolve-suite` prepare job that reads `target-suite.env`
and publishes it as a **job output** — GitHub selects a job's container before the first
step runs, so a same-job `$GITHUB_ENV` export is structurally too late. Runners stay
`ubuntu-latest` / `ubuntu-24.04-arm`, so each lane still builds on its native
architecture; only the userland the compiler links against moves. After the build, the
GLIBC gate runs over `/usr/bin/cerastream` and the bundled `libgstfallbackswitch.so`, and
the `.deb` declares `libc6 (>= ${GLIBC_FLOOR})`.

The `cross-aarch64` CI job is unchanged and stays the **cross-compile** check: it proves
the workspace still builds against an arm64 sysroot and boot-smokes the ELF under QEMU.
It is not the release path and never was.

A `workflow_dispatch` run with `publish: false` performs the whole of that — version
calculation, the containerized build, the GLIBC gate, packaging and the artifact smoke —
and stops before the tag, the GitHub release, and the apt reindex, so pre-release
validation cannot publish by accident. The `.deb` is still uploaded as a workflow
artifact, which is what an install smoke consumes.

## Build it

```bash
# from the repo root — reads TARGET_SUITE from ci/cross/target-suite.env
bash ci/cross/build-image.sh
```

The image build itself asserts the arm64 sysroot is complete (`pkg-config
--modversion srt|gstreamer-1.0|gstreamer-app-1.0`, the presence of
`/usr/include/srt/srt.h`, and a working `aarch64-linux-gnu-gcc`) and fails the
image build loudly if any piece is missing.

## Cross-compile the workspace

CI runs the container as root (ephemeral runner). **Locally**, pass `--user` + a
writable `CARGO_HOME` so the bind-mounted `target/` stays owned by you (otherwise
the artifacts come out root-owned and a later host `cargo test` cannot write them):

```bash
docker run --rm \
  --user "$(id -u):$(id -g)" -e CARGO_HOME=/tmp/cargo-home -e HOME=/tmp \
  -v "$PWD":/src -w /src cerastream-cross-aarch64 ci/cross/build-cross.sh
# -> target/aarch64-unknown-linux-gnu/release/cerastream  (ARM aarch64 ELF)
```

CI form (root, artifacts discarded with the runner):

```bash
docker run --rm -v "$PWD":/src -w /src cerastream-cross-aarch64 ci/cross/build-cross.sh
```

[`build-cross.sh`](build-cross.sh) pins the cross environment and is the single
source of truth shared by local runs and CI:

| Variable | Purpose |
|----------|---------|
| `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc` | GNU cross linker (multiarch-aware: finds `:arm64` libs under `/usr/lib/aarch64-linux-gnu`). |
| `PKG_CONFIG_ALLOW_CROSS=1` + `PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig` | Resolve the **arm64** `.pc` files (gstreamer-1.0, gstreamer-app-1.0, srt), never the host amd64 ones. |
| `BINDGEN_EXTRA_CLANG_ARGS=--target=aarch64-linux-gnu …` | bindgen parses `srt.h` with the host clang but at the arm64 target, so the `SRT_TRACEBSTATS` (`CBytePerfMon`) layout matches the aarch64 ABI (the reason ADR-0001 binds the system header). |

It builds `--workspace --release --locked` and then **fails closed** unless
`file target/aarch64-unknown-linux-gnu/release/cerastream` reports an
`ARM aarch64` ELF.

## Boot smoke (emulation only — NOT hardware validation)

After the GNU check, CI runs `build-rock.sh` in a fresh container with ARM64
WebRTC headers, Rust 1.100.0, Clang, LLD and GCC 14. Only this separate release
build goes into `cerastream-arm64`. Its `SHA256SUMS` covers the executable,
the checked-out commit and the requested Cargo features. The artifact expires
after three days and is not a release package or proof of camera operation.

The cross artifact can be smoke-booted under `qemu-aarch64-static` to prove the ELF
starts and its arm64 syscalls resolve. This is an **emulated boot smoke test only**
— it proves the binary is a runnable aarch64 ELF, NOT that hardware encode works.
Real per-platform encoder validation is gated on physical boards
([`../../docs/notes/hardware-validation.md`](../../docs/notes/hardware-validation.md)).

```bash
docker run --rm -v "$PWD":/src -w /src cerastream-cross-aarch64 \
  qemu-aarch64-static target/aarch64-unknown-linux-gnu/release/cerastream --version
```
