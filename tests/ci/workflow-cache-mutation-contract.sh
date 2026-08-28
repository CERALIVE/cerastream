#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
failures=()

assert_mutation_fails() {
  local name="$1"
  local case_dir="$tmp/$name"
  local expected=""
  local output

  mkdir -p "$case_dir/.github/workflows" "$case_dir/tests/ci" "$case_dir/ci/cross"
  cp "$root"/.github/workflows/*.yml "$case_dir/.github/workflows/"
  cp "$root/tests/ci/workflow-cache-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/release-container-contract.py" "$case_dir/tests/ci/"
  cp "$root/tests/ci/gst-plugins-rs-checkout-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/release-cache-budget-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/actions-cache-quota-contract.sh" "$case_dir/tests/ci/"
  cp "$root/tests/ci/fake-gh-cache.sh" "$case_dir/tests/ci/"
  cp "$root/ci/prepare-gst-plugins-rs-checkout.sh" "$case_dir/ci/" 2>/dev/null || true
  cp "$root/ci/enforce-release-cache-budget.sh" "$case_dir/ci/" 2>/dev/null || true
  cp "$root/ci/enforce-actions-cache-quota.sh" "$case_dir/ci/" 2>/dev/null || true
  cp "$root"/ci/cross/target-suite* "$case_dir/ci/cross/" 2>/dev/null || true

  case "$name" in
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
      sed -i 's|^    needs: \[resolve-suite, calculate-version, cache-maintenance\]$|    needs: [calculate-version, cache-maintenance]|' \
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

if ((${#failures[@]} > 0)); then
  printf 'mutations unexpectedly passed:\n' >&2
  printf ' - %s\n' "${failures[@]}" >&2
  exit 1
fi

echo "workflow cache mutation contract: PASS"
