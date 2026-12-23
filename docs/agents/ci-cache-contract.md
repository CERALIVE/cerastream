<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## CI CACHE CONTRACT

`tests/ci/workflow-cache-contract.sh` is run by the `contracts` CI job and must pass before
the workflow is accepted. `ceraui-client-live` caches `~/.bun/install/cache`
with a key containing the runner OS and `.ceraui-src/bun.lock`. Rust build jobs
cache `~/.cargo/registry`, `~/.cargo/git`, and `target/` with a Cargo.lock-derived key.
In the `rust` job only the `checks` part saves that cache; the test slices restore it.
The release matrix additionally includes the **target suite**, architecture, the active
Rust compiler fingerprint, the CeraLive SRT pin/installer inputs, and the gst-plugins-rs
tag plus immutable commit. It caches only Cargo's compressed registry archives/git databases and
reusable release dependency subdirectories. The complete Cargo-plus-target archive is
capped at 1 GB per lane. Release runs are repository-serialized and enforce a 7 GB
least-recently-used inventory ceiling before and after the two-lane matrix, reserving at
most 2 GB of incoming archives below the 10 GB repository quota. The gst-plugins-rs
checkout is reused only after the authoritative upstream tag is fetched, checkout HEAD
equals the pinned commit, and tracked, untracked, and ignored worktree state is empty;
otherwise it is replaced from the verified fetch. The aarch64 Docker build uses
BuildKit's GHA layer cache with `mode=max`.

The release cache-deletion path is `workflow_dispatch`-only. Its top-level permission is
exactly `contents: read`; only `cache-maintenance` and `cache-finalize` may hold
job-scoped `actions: write`. The workflow contract and mutation suite reject trigger or
permission broadening, including any `pull_request` release trigger.

See [`docs/notes/ci-cache-contract.md`](../notes/ci-cache-contract.md) for the
workflow inventory and verification commands.

