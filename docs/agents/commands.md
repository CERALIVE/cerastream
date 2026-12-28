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

The required `ceralive-srt` job builds and runs the tests on native amd64 in
the device's Debian suite. `changes` reads `TARGET_SUITE` from
[`target-suite.env`](../../ci/cross/target-suite.env) before GitHub selects
the container. The job checks the checkout SHA, Debian codename, architecture
and GStreamer core, base and plugin versions. The ordinary Rust jobs still
exercise the Ubuntu distribution packages.

The [pinned SRT package](../../ci/cross/README.md) replaces the distribution
runtime and supplies its own tools. Do not install it on a development host.
The suite matters: the device plugin registers the listener callback before
listening, as the pinned library requires. The job traces the held-reader
case on its first execution with GDB, without extra container privileges.
Missing debugger evidence or a failing test fails the job.

Three SRT cases must appear by exact name in the engine inventory:

- `first_returning_frame_has_the_new_colour_before_switch_selection`
- `picture_shape_survives_a_portrait_publisher_return`
- `same_colour_portrait_return_never_changes_encoder_format`

The normal run keeps Trixie's installed libav and uses the default ranks.
It runs the same-colour SD portrait case once before either HD case so an
HD failure cannot hide the SD result. Only this natural SD run uses
`--no-capture`. The runner reports the `Wide` and `PortraitSd` decoder
records from stderr even on success. It requires exactly that order,
distinct units and streams, and complete BT.601 JPEG profiles at 320x180
and 180x320. A partial receipt, even one cut inside the feed name after
`SRT `, invalidates the pair. Unrelated warnings stay private.
The records do not replace the exact test result on stdout.
On failure the runner reports the test's panic location when available.
It compares recognized caps fields from the assertion (left/right) or
the first two format changes (event/expected 640x480 encoder profile).
It does not dump the panic message. The other cases keep their relative order.
After the original roster, each of these cases runs in a fresh process
with `GST_PLUGIN_FEATURE_RANK=avdec_h264:0`. Only those extra processes
disable libav H.264. `CERASTREAM_TEST_EXPECT_H264_DECODER` tells the Rust
test to require `avdec_h264` or `openh264dec` on both the initial and
returning reader. The rank setting alone does not prove which decoder ran.
Both paths must pass the same loader, test result and frame checks.
A failure stops the job. It never triggers a retry with the other decoder.

For `first_returning_frame_has_the_new_colour_before_switch_selection` only,
`ci/srt_decoder.py` reads GStreamer diagnostics from a private stderr pipe.
It reports up to 16 distinct `srt-video` observations from the first 8 MiB.
`negotiated` means the decoder reached allocation after setting its output
format. `event` is a CAPS event arriving at a numbered switch input, not
proof that the switch selected it. `current` is the format read from a pad.
Only the test process counts, not its publishers. Missing observations are
not evidence of a decoder choice. Each path runs once: if its initial
frame assertion fails, the return sequence is not reached.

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
