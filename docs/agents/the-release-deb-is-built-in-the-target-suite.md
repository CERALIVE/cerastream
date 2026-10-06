<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## THE RELEASE `.deb` IS BUILT IN THE TARGET SUITE [EXISTS]

`ci/cross/target-suite.env` is the ONE place the device target is spelled:
`TARGET_SUITE`, `GLIBC_FLOOR`, `GST_RUNTIME_MINOR`, and the suite-coupled
`GST_PLUGINS_RS_REV`/`GST_PLUGINS_RS_COMMIT`. A suite change edits that file and
nothing else. Read it from shell through `ci/cross/target-suite-lib.sh` —
`target_suite_declared` for an audit read (taken under `env -i`, so an exported
override cannot mask drift) and `target_suite_default` where an already-set
environment variable should win.

**Why the release build moved into a container.** The aarch64 cross-build has always
linked against the declared device suite because header/runtime ABI drift is real.
That argument was never specific to cross-compiling — it applies to any host whose
userland differs from the device's — and the **native** release lanes were the one
place that ignored it. A runner-linked engine imported symbols the then-current
device could not resolve. `publish-release.yml`'s `build` matrix now runs inside
`debian:${TARGET_SUITE}-slim`.

Four consequences worth knowing before editing that workflow:

- **The suite arrives as a JOB OUTPUT, not `$GITHUB_ENV`.** GitHub selects a job's
  `container:` before the first step runs, so a same-job export is structurally too
  late. The `resolve-suite` prepare job reads the env file and publishes `suite`,
  `glibc_floor`, `gst_runtime_minor`, `gst_plugins_rs_rev`, `gst_plugins_rs_commit`.
- **The RUNNER is unchanged** (`ubuntu-latest` / `ubuntu-24.04-arm`). Each lane still
  builds on its native architecture; only the userland the compiler links against
  moves. Do not "simplify" this into a QEMU cross-build.
- **Containerized root: no `sudo`,** the slim image has none. It also has no `git`
  (so base tooling installs BEFORE `actions/checkout`, which otherwise degrades to a
  history-less REST tarball and strips the SHA `build.rs` stamps), no `rustup`, and
  no `libssl-dev` (which `cargo install cargo-c` needs and the runner image happened
  to preinstall). `$HOME` is the container's `/github/home`, so the `~/.cargo` cache
  paths are unchanged.
- **`cross-aarch64` is still the cross-compile check,** not the release path.

**Two fail-closed gates back it up.** `ci/check-glibc-floor.sh` runs over
`/usr/bin/cerastream` AND the bundled `libgstfallbackswitch.so` — both, because a
plugin is `dlopen`'d by the device's GStreamer and an over-ceiling import there
produces no package-manager warning at all — and the `.deb` declares
`libc6 (>= ${GLIBC_FLOOR})`, which fpm emits nothing of its own for. Building in the
suite container should make the gate unreachable; it exists so a regression is a red
build rather than a dead board, and so a broken install is a *refused* install
instead of a crash-loop.

**Validation mode.** A `workflow_dispatch` run with `publish: false` performs version
calculation, the containerized build, the GLIBC gate, packaging and a clean-container
install smoke, then stops: no tag, no GitHub release, no apt reindex. The build job
uploads the `.deb` as a workflow **artifact**, and a separate native-architecture job
installs it in a fresh container for the declared target suite: the SRT runtime comes from its
checksum-pinned release asset, while the UVC source package is the only unavailable
first-party dependency intentionally ignored for the load-only checks. An artifact
upload is not a publication, so pre-release validation cannot release by accident.

**Release-source integrity.** `release-source` rejects every dispatch ref except
`refs/heads/main`, requires the event SHA to equal the clean checkout and remain
reachable from fetched `origin/main`, then publishes that one SHA to every build lane.
`CERASTREAM_RELEASE_SHA` makes `build.rs` fail rather than emit `+unknown` when git
cannot resolve that exact commit, and `ci/check-release-integrity.sh version` requires
the binary's CalVer + short SHA to match before packaging. Publication first requires
GitHub immutable releases plus the active, no-bypass `Immutable release tags` ruleset
covering `refs/tags/v*`. The create-reference API atomically claims the tag at the
built SHA and fails if it already exists. Existing releases are refused BEFORE that
claim and again immediately before `gh release create --verify-tag --draft`, so no
concurrent release is reused or overwritten. Every draft asset is downloaded and
byte-compared with its local source before publication. Tag + release state are checked
while draft and again after publication, immediately before APT dispatch.
Container lanes also persist `safe.directory` for exactly `GITHUB_WORKSPACE` after
`actions/checkout` restores its temporary `HOME`, then prove `HEAD` still equals the
validated SHA before invoking Cargo; otherwise `build.rs` cannot inspect the mounted
checkout even though checkout itself succeeded.
Historical `v2026.8.6` is deliberately not moved: its tag and artifacts came from
different commits, so `2026.8.7` is the first release eligible under this guard.
Incident, failure cleanup, and verification record:
[`docs/notes/release-integrity.md`](../notes/release-integrity.md).

Gates: `python3 tests/ci/release-container-contract.py --self-test` (parses the YAML —
`container:` attached to the build job, image resolved from the output rather than a
suite literal, both arms on their native runners, the gate naming both ELFs, the libc6
floor in the fpm call, `sign-and-publish` gated on the input; twelve mutations must all
be rejected) and `bash ci/check-gst-rev.sh` (the plugin tag's minor must equal
`GST_RUNTIME_MINOR`, and no workflow or `ci/` script may re-spell the pin).

