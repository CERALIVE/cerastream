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
- when supplied, `approved_sha` must be the full, lowercase 40-character
  owner-approved commit SHA and match the event SHA. Pass it on owner-approved
  releases; leaving it empty preserves the existing canonical-source checks;
- the checked-out `HEAD` must equal the event SHA;
- that SHA must still be an ancestor of the fetched `origin/main` so a queued run
  remains valid if `main` advances after dispatch;
- the checkout must be clean.

Every release build checks out that explicit SHA. It is also passed to
`build.rs` as `CERASTREAM_RELEASE_SHA`; inability to resolve git `HEAD`, or any
SHA mismatch, is a build error in release mode. The built binary must report
exactly `cerastream <workspace-version>+<source-sha[0:7]>`; `+unknown`, a stale
CalVer, or a different SHA all fail before packaging.

The build lanes run in job containers. `actions/checkout` adds the mounted workspace
to Git's `safe.directory` list under a temporary `HOME`, then restores `HOME` when the
action exits. The workflow therefore persists trust for exactly `GITHUB_WORKSPACE`
under the container's real home and immediately proves `HEAD == source_sha` before
Cargo runs. Without that step, `build.rs` cannot read the otherwise-correct checkout.

Publication requires two repository policies, both enabled on 2026-08-31:

- immutable releases, which lock a published release's tag and assets;
- the active `Immutable release tags` tag ruleset, with no bypass actors, which
  covers `refs/tags/v*` and prevents deletion or force updates from the moment a
  release tag is created.

The workflow verifies both policies before mutating GitHub and refuses an existing
draft or published release before claiming any tag. It also prepares and writes the
release body before claiming the tag. Any failure in that step, including a size
check or a file write failure, stops the run before it claims a tag, so a failed
preparation cannot leave a protected tag without a release. The workflow then
claims the tag with GitHub's create-reference API, an atomic operation that fails
if the tag already exists, and fetches and peels it back to `source_sha`. Draft
creation uses `gh release create --verify-tag --draft` and repeats the existing-release refusal
immediately before upload, so a concurrent creator cannot be reused or overwritten.
The workflow downloads the complete draft asset set and requires every file to be
present and byte-identical to the locally built package, archive, or checksum before
publication. After publication, it verifies the now-immutable tag and public release
immediately before triggering the centralized APT reindex.

A failure after the atomic tag claim remains fail-closed but may leave a protected
tag or draft release. Do not rerun around it: inspect the failed run and draft
first. If the attempt must be discarded, an administrator deletes the draft,
temporarily disables the `Immutable release tags` ruleset, deletes only that
unpublished tag, and restores the ruleset before retrying. A published immutable
release is never cleaned up or reused this way.

The executable policy is `ci/check-release-integrity.sh`. Its contract test
creates a real temporary Git history and proves both directions: canonical and
queued-main commits pass; feature refs, orphaned feature commits, dirty trees,
mismatched event SHAs, wrong tag targets, missing tags, `+unknown`, wrong CalVer,
wrong binary SHAs, mutable-release policy, incomplete tag protection, and ruleset
bypasses fail.

## Maintainer release notes

When dispatching **Publish Release**, optionally set `release_notes` to Markdown
describing what changed. Multiline notes appear verbatim above the generated
build, provenance, package, and installation details. Omitted, empty, or
whitespace-only notes leave the generated body unchanged. The combined body
must fit within 120,000 UTF-8 bytes. Validation runs (`publish=false`) do not
require notes.

## Verification

```bash
bash tests/ci/release-integrity-contract.sh
python3 tests/ci/release-notes-contract.py -v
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
