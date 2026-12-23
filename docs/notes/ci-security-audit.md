# Workflow security audit, 2026-12-16

Run `actionlint .github/workflows/ci.yml .github/workflows/publish-release.yml`
and `uvx zizmor .github/workflows` from the repository root. Zizmor 1.33.1
ran in its default offline mode. It returned 14, not a clean exit. The
following exceptions account for all 38 high findings and there were no
medium findings. Line numbers refer to files in `.github/workflows/`.

## High findings retained

`unpinned-uses` (34): our policy keeps GitHub's `actions/*` on major tags.
These tags can move. The cache contract also requires `actions/cache@v6`
literally. All other action owners use full commit IDs. The `contracts` job runs
`tests/ci/third-party-action-pins.sh` to check those IDs and major comments.

| File | Lines |
| --- | --- |
| `ci.yml` | 49, 74, 133, 142, 232, 236, 269, 278, 305, 315, 333, 352, 390, 413, 422, 451, 463, 491 |
| `publish-release.yml` | 63, 97, 135, 188, 235, 294, 471, 499, 505, 528, 556, 567 |
| `publish-bindings.yml` | 37, 44, 52, 66 |

`cache-poisoning` (4): `publish-bindings.yml:39,44,52,66`. The publisher
can reuse cached inputs. The [cache contract](../agents/ci-cache-contract.md)
requires the Bun and Cargo caches at 44 and 66. The other two reports concern
setup-bun and setup-node defaults. The bindings publisher is due for removal
with the client migration. Only its third-party action pin changed here.

## Checkout credentials

The following `artipacked` reports are low severity. While the repository
is private, these jobs need credentials after checkout for `git fetch`:

* `ci.yml:232`: `loc-gate` fetches `origin/main` for the diff and debt check.
* `publish-release.yml:62`: `release-source` checks the dispatched commit
  against a fresh `origin/main`.
* `publish-release.yml:555`: `sign-and-publish` fetches the tag after claiming
  it, while the release is a draft and after publication. Validation without
  publishing does not exercise this job.

None of these three jobs uploads the checkout. Revisit credential persistence
when the repository becomes public. `publish-bindings.yml:37` retains the
checkout default until that workflow is removed.

The remaining low reports concern package installs at `publish-release.yml:357`
and `publish-bindings.yml:58`. The two informational `template-injection`
reports in the bindings publish step concern the choice of `next` or `latest`.
