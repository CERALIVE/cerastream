#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
failures=()

bash "$root/tests/ci/srt-provenance-contract.sh"

assert_mutation_fails() {
  local name="$1"
  local case_dir="$tmp/$name"
  local expected=""
  local output

  mkdir -p "$case_dir/.github/workflows" "$case_dir/tests/ci" "$case_dir/ci/cross" \
    "$case_dir/crates/cerastream"
  cp "$root"/.github/workflows/*.yml "$case_dir/.github/workflows/"
  cp "$root/tests/ci/workflow-cache-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/release-container-contract.py" "$case_dir/tests/ci/"
  cp "$root/tests/ci/gst-plugins-rs-checkout-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/release-cache-budget-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/actions-cache-quota-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/release-integrity-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/release-notes-contract.py" "$case_dir/tests/ci/"
  cp "$root/tests/ci/ci-summary-contract.py" "$case_dir/tests/ci/"
  cp "$root/tests/ci/fake-gh-cache.sh" "$case_dir/tests/ci/"
  cp "$root/ci/check-release-integrity.sh" "$case_dir/ci/"
  cp "$root/crates/cerastream/build.rs" "$case_dir/crates/cerastream/"
  cp "$root/ci/prepare-gst-plugins-rs-checkout.sh" "$case_dir/ci/" 2>/dev/null || true
  cp "$root/ci/enforce-release-cache-budget.sh" "$case_dir/ci/" 2>/dev/null || true
  cp "$root/ci/enforce-actions-cache-quota.sh" "$case_dir/ci/" 2>/dev/null || true
  cp "$root"/ci/cross/target-suite* "$case_dir/ci/cross/" 2>/dev/null || true

  case "$name" in
    missing-client-cache)
      sed -i '/^      - name: Cache Bun install$/,/^$/d' "$case_dir/.github/workflows/ci.yml"
      expected="ceraui-client-live:Cache Bun install must use actions/cache@v6"
      ;;
    wrong-client-lockfile)
      sed -i 's|\.ceraui-src/bun\.lock|other/bun.lock|' "$case_dir/.github/workflows/ci.yml"
      expected="ceraui-client-live Bun lockfile cache key"
      ;;
    missing-test-slice)
      sed -i 's|part: \[checks, 1/3, 2/3, 3/3\]|part: [checks, 1/3, 2/3]|' "$case_dir/.github/workflows/ci.yml"
      expected="every test slice must run exactly once"
      ;;
    action-v1)
      sed -i '0,/actions\/cache@v6/s//actions\/cache@v1/' "$case_dir/.github/workflows/ci.yml"
      ;;
    missing-release-target-path)
      sed -i '/^            target\/release\/deps$/d' "$case_dir/.github/workflows/publish-release.yml"
      ;;
    commented-checkout-guard)
      sed -i '/^        run: bash ci\/prepare-gst-plugins-rs-checkout.sh$/c\        run: |\n          # bash ci/prepare-gst-plugins-rs-checkout.sh' \
        "$case_dir/.github/workflows/publish-release.yml"
      ;;
    expanded-release-cargo)
      sed -i 's|^            ~/.cargo/registry/cache$|            ~/.cargo/registry|' \
        "$case_dir/.github/workflows/publish-release.yml"
      ;;
    missing-cache-finalize)
      sed -i '/^  cache-finalize:/,/^  sign-and-publish:/ s|^        run: bash ci/enforce-actions-cache-quota.sh$|        run: echo missing-cache-finalize|' \
        "$case_dir/.github/workflows/publish-release.yml"
      ;;
    unbounded-release-archive)
      sed -i 's/CACHE_MAX_BYTES:-1000000000/CACHE_MAX_BYTES:-9000000000/' \
        "$case_dir/ci/enforce-release-cache-budget.sh"
      ;;
    unbudgeted-release-path)
      sed -i '/^            target\/release\/deps$/a\            target/unbudgeted' \
        "$case_dir/.github/workflows/publish-release.yml"
      ;;
    top-level-actions-write)
      sed -i '/^permissions:$/a\  actions: write' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="top-level permissions must be exactly contents: read"
      ;;
    build-actions-write)
      sed -i '/^  build:/,/^  cache-finalize:/ { /^    runs-on:/a\    permissions:\n      actions: write\n      contents: read
      }' "$case_dir/.github/workflows/publish-release.yml"
      expected="job permissions must belong only to quota and publish jobs"
      ;;
    pull-request-trigger)
      sed -i '/^on:$/a\  pull_request:' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="triggers must be workflow_dispatch only"
      ;;
    uncontainerized-build)
      sed -i '/^    container:$/,+1d' "$case_dir/.github/workflows/publish-release.yml"
      expected="\`build\` must run in a container"
      ;;
    literal-container-suite)
      sed -i 's|^      image: debian:.*-slim$|      image: debian:bookworm-slim|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="container image must be"
      ;;
    build-without-resolve-suite)
      sed -i 's|^    needs: \[release-source, resolve-suite, calculate-version, cache-maintenance\]$|    needs: [release-source, calculate-version, cache-maintenance]|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="must wait for pre-build cache maintenance"
      ;;
    fpm-without-libc-floor)
      sed -i '/^            --depends "libc6 (>= \${GLIBC_FLOOR})" \\$/d' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="fpm invocation must carry"
      ;;
    glibc-gate-skips-the-plugin)
      sed -i '/libgstfallbackswitch\.so"$/d' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="GLIBC gate must inspect"
      ;;
    ungated-publish)
      sed -i '/^    if: \${{ inputs.publish }}$/d' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="must be gated on the \`publish\` input"
      ;;
    noncanonical-release-source)
      sed -i 's|bash ci/check-release-integrity.sh source|echo source-check-removed|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="source-identity guard"
      ;;
    ambiguous-release-version)
      sed -i '/bash ci\/check-release-integrity.sh version/,+1d' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="verify the binary version"
      ;;
    permissive-release-build-script)
      sed -i '/let expected = env::var(RELEASE_SHA_ENV)/c\    let expected: Option<String> = None;' \
        "$case_dir/crates/cerastream/build.rs"
      expected="build.rs must reject a release SHA"
      ;;
    missing-release-policy)
      sed -i 's|bash ci/check-release-integrity.sh policy|echo policy-check-removed|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="require immutable release policy"
      ;;
    non-atomic-release-tag)
      sed -i 's|gh api --method POST|echo atomic-tag-claim-removed|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="claim the release tag atomically"
      ;;
    reusable-release-creation)
      sed -i 's|args=(release create|args=(release upload|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="create a new release without action reuse semantics"
      ;;
    existing-release-not-refused)
      sed -i '/if gh release view "${TAG}"/d' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="refuse an existing release before asset upload"
      ;;
    no-preclaim-release-refusal)
      sed -i '0,/if gh release view "${TAG}"/{/if gh release view "${TAG}"/d;}' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="refuse an existing release before tag claim and again before upload"
      ;;
    no-draft-asset-download)
      sed -i 's|gh release download "${TAG}"|echo draft-download-removed|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="download the draft assets for verification"
      ;;
    no-draft-asset-byte-check)
      sed -i 's|cmp -s "${local_asset}" "${remote_asset}"|true|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="byte-compare every downloaded draft asset"
      ;;
    missing-final-tag-verification)
      sed -i '/^      - name: Verify published release provenance$/,/^      - name: Trigger centralized APT reindex$/ s|bash ci/check-release-integrity.sh tag|echo final-tag-check-removed|' \
        "$case_dir/.github/workflows/publish-release.yml"
      expected="verify the tag after claim, while draft, and after publication"
      ;;
    policy-allows-bypass)
      sed -i 's/  \[\[ "$bypass_count" == "0" \]\] ||/  true ||/' \
        "$case_dir/ci/check-release-integrity.sh"
      expected="policy guard must reject release-tag protection bypass actors"
      ;;
    *)
      echo "unknown mutation: $name" >&2
      exit 1
      ;;
  esac
  # A mutation may break either contract: the shell one owns cache/permission/
  # trigger text, the structural one owns containerization and packaging shape.
  # Rejection by EITHER is a pass; surviving both is the failure.
  cache_output="$(bash "$case_dir/tests/ci/workflow-cache-contract.sh" 2>&1)" && cache_ok=1 || cache_ok=0
  structure_output="$(python3 "$case_dir/tests/ci/release-container-contract.py" 2>&1)" && structure_ok=1 || structure_ok=0
  output="${cache_output}"$'\n'"${structure_output}"
  if ((cache_ok == 1 && structure_ok == 1)); then
    failures+=("$name")
  elif [[ -n "$expected" && "$output" != *"$expected"* ]]; then
    failures+=("$name (wrong failure)")
  fi
}

assert_mutation_fails missing-client-cache
assert_mutation_fails wrong-client-lockfile
assert_mutation_fails missing-test-slice
assert_mutation_fails action-v1
assert_mutation_fails missing-release-target-path
assert_mutation_fails commented-checkout-guard
assert_mutation_fails expanded-release-cargo
assert_mutation_fails missing-cache-finalize
assert_mutation_fails unbounded-release-archive
assert_mutation_fails unbudgeted-release-path
assert_mutation_fails top-level-actions-write
assert_mutation_fails build-actions-write
assert_mutation_fails pull-request-trigger
assert_mutation_fails uncontainerized-build
assert_mutation_fails literal-container-suite
assert_mutation_fails build-without-resolve-suite
assert_mutation_fails fpm-without-libc-floor
assert_mutation_fails glibc-gate-skips-the-plugin
assert_mutation_fails ungated-publish
assert_mutation_fails noncanonical-release-source
assert_mutation_fails ambiguous-release-version
assert_mutation_fails permissive-release-build-script
assert_mutation_fails missing-release-policy
assert_mutation_fails non-atomic-release-tag
assert_mutation_fails reusable-release-creation
assert_mutation_fails existing-release-not-refused
assert_mutation_fails no-preclaim-release-refusal
assert_mutation_fails no-draft-asset-download
assert_mutation_fails no-draft-asset-byte-check
assert_mutation_fails missing-final-tag-verification
assert_mutation_fails policy-allows-bypass

if ((${#failures[@]} > 0)); then
  printf 'mutations unexpectedly passed:\n' >&2
  printf ' - %s\n' "${failures[@]}" >&2
  exit 1
fi

echo "workflow cache mutation contract: PASS"
