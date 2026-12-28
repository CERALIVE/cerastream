<!-- Moved verbatim from AGENTS.md on 2026-12-07 to keep it within its 10 KiB budget -->

## COMMANDS
CI definition: `.github/workflows/ci.yml` (read all jobs for platform prerequisites).
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --all --profile ci
cargo test --all # documented fallback when nextest is unavailable
cargo test --doc --all
cargo test -p cerastream-ipc
cargo clippy -p cerastream-core --features webrtc --all-targets -- -D warnings
# WebRTC Nextest: .github/workflows/ci.yml, rust job, "webrtc feature (clippy + real-webrtcbin tests)".
python3 -m unittest discover -s scripts/tests -v
python3 scripts/check_loc.py check-register --base origin/main
python3 scripts/check_loc.py gate --base origin/main
cargo build -p cerastream-ipc --example ipc-echo-server
# With CeraUI main checked out in .ceraui-src, using its packageManager pin:
export CERASTREAM_TEST_ENGINE="$PWD/target/debug/examples/ipc-echo-server"
(cd .ceraui-src && bun install --frozen-lockfile && cd packages/cerastream &&
  CERASTREAM_REQUIRE_ENGINE=1 bun test ./tests/client-live.test.ts)
```
Use `CERASTREAM_E2E_SECS=5` for PR-fast soaks; unset it for release-full.

`sources_hotplug` reports `SKIP` locally rather than changing kernel modules.
Only the disposable Rust test slices set `CERASTREAM_CI_HOTPLUG=1` with `CI=true`.
They install v4l2loopback and configure udev before the test loads the camera
and unloads it to verify removal. Missing prerequisites fail the CI run.

### Device SRT

The `ceralive-srt` job uses a separate runner and Cargo cache. It installs
the [pinned package](../../ci/cross/README.md), which replaces the distribution
runtime and supplies its own tools. Do not install it on a development host.

`ci/ceralive_srt.py` checks a second download against the same package checksum.
It compares the resolved path and SHA-256 of each loaded SRT library with that
package, first during tool, plugin and test discovery, then during execution.
It runs the default transport tests, including the ignored cadence and loopback
cases, and the engine's retry, standby, return-output and stop-tail tests.

Offline checks without installation:

```bash
bash tests/ci/srt-installer-entrypoint.sh
bash tests/ci/srt-provenance-contract.sh
python3 tests/ci/ceralive-srt-contract.py
python3 tests/ci/ci-summary-contract.py
```
