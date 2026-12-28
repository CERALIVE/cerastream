# CI cache contract

Status: `[EXISTS]`

The cerastream workflows keep dependency and build caches scoped to the inputs that
can make a restored artifact unsafe or stale.

| Workflow surface | Cache | Key inputs | Required paths or mode |
|---|---|---|---|
| `ci.yml` `ceraui-client-live` | Bun install store | runner OS + `.ceraui-src/bun.lock` | `~/.bun/install/cache` |
| `ci.yml` Ubuntu Rust jobs | Cargo and compiled targets | runner OS + job role + `Cargo.lock` | `~/.cargo/registry`, `~/.cargo/git`, `target/` |
| `ci.yml` `ceralive-srt` | Separate Debian Cargo and fallbackswitch caches | runner OS, job role, device suite, architecture, compiler fingerprint and `target-suite.env`; Cargo also includes `Cargo.lock` and the SRT pin and installer | `~/.cargo/registry`, `~/.cargo/git`, `target/`; plugin target `/tmp/gst-plugins-rs-target` |
| `ci.yml` aarch64 cross-build | Docker layers | BuildKit GHA backend | `--cache-from type=gha`, `--cache-to type=gha,mode=max` |
| `ci.yml` Ubuntu fallbackswitch plugin | Plugin build target | runner OS + hash of `ci/cross/target-suite.env` | `/tmp/gst-plugins-rs-target` |
| `publish-release.yml` build matrix | Compressed Cargo dependency stores and reusable release targets | runner OS + **target suite** + arch + Rust compiler fingerprint + `Cargo.lock` + CeraLive SRT pin/installer inputs + gst-plugins-rs tag and immutable commit | `~/.cargo/registry/cache`, `~/.cargo/git/db`; selected workspace/plugin release dependency subdirectories |

The CI plugin cache speeds up compilation but does not cache the source checkout.
The Rust, device SRT and generic boot jobs clone from the authoritative upstream. The
shared build script retries an HTTP 500, 502, 503 or 504 twice (after 2 and 4
seconds); exhausted retries, other clone errors (including every 4xx), a mismatched
pin, and an unloadable plugin all fail the job. `bash tests/ci/fallbackswitch-fetch-contract.sh` exercises the clone
failure paths without depending on upstream availability.

The release matrix runs inside `debian:${TARGET_SUITE}-slim`, so the cache paths
resolve under the container's `$HOME` (`/github/home`) rather than the runner's. The
paths are unchanged — `~` expands to whichever `$HOME` the job has — but the suite is
part of the key, because a suite flip changes the ABI every cached artifact was built
against.

The release workflow never caches expanded Cargo sources/checkouts, the plugin source
checkout, or the complete `target/` tree. After artifact upload it measures the complete
cache payload: compressed Cargo registry archives, Cargo git databases, and every
selected workspace/plugin target path. If the total exceeds 1,000,000,000 bytes, target
artifacts are removed first; if Cargo stores alone still exceed the limit, those stores
are removed too. The post-save payload is therefore at most 1 GB per lane and 2 GB for
the current two-lane matrix.

Release workflow concurrency is repository-wide rather than ref-specific, so two
release matrices cannot write cache generations simultaneously. A single maintenance
job inventories all repository caches and evicts least-recently-used entries to 7 GB
before the matrix. A second maintenance job repeats that reconciliation after both
`actions/cache` post-save operations and before publishing. The 7 GB retained ceiling
plus at most 2 GB incoming leaves 1 GB headroom below the 10 GB repository quota.

Before reusing the cached gst-plugins-rs checkout, the workflow explicitly fetches the
pinned tag from the authoritative upstream URL into an isolated verifier repository.
The fetched tag must peel to the immutable pinned commit. Reuse also requires cached
checkout HEAD to equal that commit and `git status` to report no tracked, untracked, or
ignored state. Dirty or stale content is replaced wholesale from the isolated verified
fetch, so poisoned source/build payload cannot survive. An unavailable upstream or moved
tag fails closed before cached content can be used.

## Repository inventory and eviction

The read-only inventory captured on 2026-07-12 contained 34 entries totaling
11,136,566,123 bytes, already above the documented 10 GB quota. Inspect current state:

```bash
gh cache list --repo CERALIVE/cerastream --limit 10000 \
  --sort last_accessed_at --order asc \
  --json id,key,sizeInBytes,lastAccessedAt
```

The `cache-maintenance` and `cache-finalize` jobs run this tested eviction procedure
automatically. An authorized maintainer can invoke the same least-recently-used cleanup
without dispatching a release:

```bash
GITHUB_REPOSITORY=CERALIVE/cerastream \
CERASTREAM_CACHE_RETAIN_BYTES=7000000000 \
CERASTREAM_CACHE_MAX_INCOMING_BYTES=2000000000 \
CERASTREAM_CACHE_QUOTA_BYTES=10000000000 \
bash ci/enforce-actions-cache-quota.sh
```

The command requires `GH_TOKEN`/`gh` authorization with Actions write permission. It
fails before deletion when retained plus incoming budgets exceed quota, deletes oldest
cache IDs until the retained ceiling is met, then re-inventories and fails closed if the
verified total is still too high. GitHub's cache list lags behind deletions, so after an
eviction it re-reads up to `CERASTREAM_CACHE_VERIFY_ATTEMPTS` times (1-6, default 6),
waiting `CERASTREAM_CACHE_VERIFY_DELAY_SECONDS` (0-10, default 10) in between, and prints
each total. The waits add up to at most 50 seconds of the 10 minute job. Values outside
those ranges, and budgets longer than 15 digits, are refused before the first `gh` call.
Every read must return one JSON array whose entries have a whole `id` and `sizeInBytes`;
anything else fails closed, while `[]` counts as zero bytes.

The release workflow is `workflow_dispatch`-only: it has no `pull_request` or push
trigger. Workflow-level permissions are exactly `contents: read`. Job-level
`actions: write` belongs only to `cache-maintenance` and `cache-finalize`; the build job
cannot delete caches, and `sign-and-publish` escalates only `contents: write`. Structural
and mutation contracts reject top-level Actions write, build-job Actions write, or any
PR trigger before the quota helper can become reachable from an unsafe event.

Run the focused contract locally with:

```bash
bash tests/ci/workflow-cache-contract.sh
bash tests/ci/workflow-cache-mutation-contract.sh
bash tests/ci/actions-cache-quota-contract.sh
bash tests/ci/check-glibc-floor-test.sh
bash ci/check-gst-rev.sh
python3 tests/ci/release-container-contract.py --self-test
```

All of them run after checkout in the `contracts` job of `ci.yml` (`check-gst-rev.sh` runs
in `supply-chain`). The structural contract ties exact cache action versions, paths,
keys, and executable safeguards to their YAML steps; mutation coverage proves that
action downgrades, missing release paths, and comment-only safeguards fail. It also
locks exact release triggers and permission ownership. Behavioral shell contracts cover
clean authoritative checkout reuse/replacement, complete archive budgeting, and
least-recently-used repository inventory/eviction.

Two contracts parse the release workflow as YAML rather than as text.
`release-container-contract.py` checks structural properties: `container:` has to be attached to
the build job, its image has to be resolved from `resolve-suite`'s output rather than
written as a literal suite, both matrix arms have to stay on their native runners, the
GLIBC gate has to name both shipped ELFs, the fpm call has to carry the libc6 floor, and
`sign-and-publish` has to stay gated on the `publish` input. `--self-test` mutates the
parsed document and fails if any mutation survives.

`release-notes-contract.py` runs the parsed release body step with synthetic dispatch
events. It checks optional input, preclaim ordering, byte-identical fallback, literal
notes, and the UTF-8 size boundary. It requires Python 3.11 or newer and PyYAML,
and runs through `workflow-cache-contract.sh`. The mutation harness runs that shell
entry point and the container contract and treats rejection by either as a pass.

`ci-summary-contract.py` runs the parsed `CI summary` step of `ci.yml` for each
gated job and result under both change-detection verdicts. A failed or cancelled
dependency is red. A skipped one is red when `changes` reported code and green on a
documentation-only change. It also pins `if: always()`, a `needs:` list naming every
other job, and the step's two inputs. It needs PyYAML, runs through
`workflow-cache-contract.sh`, and the mutation harness copies it into every case.
It also checks the device job independently of that job's own steps. It runs
the suite resolver on valid and malformed inputs, exercises the GStreamer
version guard with mixed package versions, and rejects host cache fallbacks.
