# Release source integrity

## Status

**Implemented.** A release build is accepted only when one canonical commit owns
the source checkout, binary version stamp, Git tag, and GitHub Release.

## The immutable `v2026.8.6` incident

`v2026.8.6` is retained as historical evidence and must not be moved or deleted.
Its tag resolves to canonical `main` commit
`3d367c6a2786127c309324501eb39fb4b281b387`, whose workspace version is still
`2026.8.5`. Workflow run
[`33361288687`](https://github.com/CERALIVE/cerastream/actions/runs/33361288687)
built the published artifacts from a different commit,
`ade588331044f61e769f323d8a3851b1f54d9642`, on
`fix/post-stop-watchdog-rga`. That unmerged commit carries the `2026.8.6`
workspace-version bump. The resulting binary reports an ambiguous `+unknown`
build id, so checking out the public tag cannot reproduce the published package.

The release number is already public and pinned downstream. Correcting it by
moving the tag would replace one provenance defect with mutable release history.
The workspace therefore skips directly from `2026.8.5` on canonical `main` to
`2026.8.7`; `2026.8.7` is the first release eligible under the guard below.

## Root cause

Three independent defaults aligned into one split-source release:

1. `workflow_dispatch` allowed an operator to select any branch, and no job
   rejected a non-`main` event ref.
2. Every checkout implicitly used that selected event SHA, so both native lanes
   legitimately built the unmerged feature commit.
3. `softprops/action-gh-release` was not given `target_commitish`. When it created
   the absent tag, GitHub used the repository default branch (`main`) rather than
   the commit the workflow had built.

The binary's build script independently converted any git-resolution failure to
`unknown`, including release builds. That fallback hid the last signal which
should have stopped publication.

## Enforced contract

`.github/workflows/publish-release.yml` now establishes one `source_sha` before
any version calculation or build work:

- the dispatch ref must be exactly `refs/heads/main`;
- the checked-out `HEAD` must equal the event SHA;
- that SHA must still be an ancestor of the fetched `origin/main` so a queued run
  remains valid if `main` advances after dispatch;
- the checkout must be clean.

Every release build checks out that explicit SHA. It is also passed to
`build.rs` as `CERASTREAM_RELEASE_SHA`; inability to resolve git `HEAD`, or any
SHA mismatch, is a build error in release mode. The built binary must report
exactly `cerastream <workspace-version>+<source-sha[0:7]>`; `+unknown`, a stale
CalVer, or a different SHA all fail before packaging.

Publication stays draft-only until GitHub has created the tag with
`target_commitish: source_sha` and the workflow has fetched and peeled that tag
back to the same commit. Only then does it publish the GitHub Release and trigger
the centralized APT reindex. A tag mismatch therefore exposes neither a public
release nor an APT index update.

The executable policy is `ci/check-release-integrity.sh`. Its contract test
creates a real temporary Git history and proves both directions: canonical and
queued-main commits pass; feature refs, orphaned feature commits, dirty trees,
mismatched event SHAs, wrong tag targets, missing tags, `+unknown`, wrong CalVer,
and wrong binary SHAs fail.

## Verification

```bash
bash tests/ci/release-integrity-contract.sh
bash tests/ci/workflow-cache-contract.sh
python3 tests/ci/release-container-contract.py --self-test

# After merge, exercise the real native-architecture release build without a tag.
gh workflow run publish-release.yml \
  --repo CERALIVE/cerastream \
  --ref main \
  -f release_type=stable \
  -f publish=false
```

For a published release, verify all three identities independently:

```bash
git show v<version>:Cargo.toml
git rev-parse 'v<version>^{commit}'
dpkg-deb -x cerastream_<version>_<arch>.deb rootfs
rootfs/usr/bin/cerastream --version
```
