#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ci_workflow="$root/.github/workflows/ci.yml"
bindings_workflow="$root/.github/workflows/publish-bindings.yml"
release_workflow="$root/.github/workflows/publish-release.yml"
cargo_registry_path=$'\x7e/.cargo/registry'
cargo_git_path=$'\x7e/.cargo/git'
release_cargo_registry_path=$'\x7e/.cargo/registry/cache'
release_cargo_git_path=$'\x7e/.cargo/git/db'
bun_install_cache_path=$'\x7e/.bun/install/cache'
expression_marker='$'
failures=()

job_block() {
  local workflow="$1"
  local job="$2"
  awk -v wanted="$job" '
    /^  [A-Za-z0-9_-]+:/ {
      current = $1
      sub(/:$/, "", current)
      in_job = current == wanted
    }
    in_job { print }
  ' "$workflow"
}

step_block() {
  local workflow="$1"
  local job="$2"
  local step="$3"
  job_block "$workflow" "$job" | awk -v wanted="$step" '
    /^      - / {
      if (in_step) done = 1
      if (!done) in_step = $0 == "      - name: " wanted
    }
    in_step && !done { print }
  '
}

cache_paths() {
  awk '
    /^          path: / {
      value = substr($0, 17)
      if (value == "|") {
        in_paths = 1
      } else if (value !~ /^#/) {
        print value
      }
      next
    }
    in_paths && /^            [^#]/ {
      value = substr($0, 13)
      sub(/[[:space:]]+$/, "", value)
      print value
      next
    }
    in_paths { in_paths = 0 }
  '
}

fail() {
  failures+=("$1")
}

assert_exact_line() {
  local label="$1"
  local block="$2"
  local line="$3"
  grep -Fxq -- "$line" <<<"$block" || fail "$label"
}

assert_path() {
  local label="$1"
  local block="$2"
  local expected="$3"
  cache_paths <<<"$block" | grep -Fxq -- "$expected" || fail "$label"
}

assert_no_path() {
  local label="$1"
  local block="$2"
  local rejected="$3"
  if cache_paths <<<"$block" | grep -Fxq -- "$rejected"; then
    fail "$label"
  fi
}

assert_key_regex() {
  local label="$1"
  local block="$2"
  local pattern="$3"
  local key
  key="$(awk '/^          key: / { print substr($0, 16); exit }' <<<"$block")"
  grep -Eq -- "$pattern" <<<"$key" || fail "$label"
}

executable_commands() {
  awk '
    /^        run: \|/ { in_run = 1; next }
    /^        run: / {
      command = substr($0, 14)
      if (command !~ /^#/) print command
      next
    }
    in_run && /^          / {
      command = substr($0, 11)
      sub(/^[[:space:]]+/, "", command)
      sub(/[[:space:]]+$/, "", command)
      if (command !~ /^#/) print command
      next
    }
    in_run { in_run = 0 }
  '
}

assert_executable_command() {
  local label="$1"
  local block="$2"
  local expected="$3"
  executable_commands <<<"$block" | grep -Fxq -- "$expected" || fail "$label"
}

assert_executable_fragment() {
  local label="$1"
  local block="$2"
  local expected="$3"
  executable_commands <<<"$block" | grep -Fq -- "$expected" || fail "$label"
}

assert_quota_job() {
  local job="$1"
  local block
  local step
  block="$(job_block "$release_workflow" "$job")"
  step="$(step_block "$release_workflow" "$job" "Inventory and evict least-recently-used caches")"
  assert_exact_line "publish-release.yml:${job} actions write permission" "$block" \
    "      actions: write"
  assert_exact_line "publish-release.yml:${job} 7 GB retained budget" "$step" \
    '          CERASTREAM_CACHE_RETAIN_BYTES: "7000000000"'
  assert_exact_line "publish-release.yml:${job} 2 GB incoming budget" "$step" \
    '          CERASTREAM_CACHE_MAX_INCOMING_BYTES: "2000000000"'
  assert_exact_line "publish-release.yml:${job} 10 GB quota" "$step" \
    '          CERASTREAM_CACHE_QUOTA_BYTES: "10000000000"'
  assert_executable_command "publish-release.yml:${job} executable quota enforcement" "$step" \
    'bash ci/enforce-actions-cache-quota.sh'
}

assert_cache_action() {
  local workflow="$1"
  local job="$2"
  local step="$3"
  local block
  block="$(step_block "$workflow" "$job" "$step")"
  assert_exact_line "${workflow##*/}:${job}:${step} must use actions/cache@v6" "$block" \
    "        uses: actions/cache@v6"
}

assert_cargo_cache() {
  local workflow="$1"
  local job="$2"
  local block
  block="$(step_block "$workflow" "$job" "Cache cargo")"
  assert_cache_action "$workflow" "$job" "Cache cargo"
  assert_path "${workflow##*/}:${job} Cargo registry cache" "$block" "$cargo_registry_path"
  assert_path "${workflow##*/}:${job} Cargo git cache" "$block" "$cargo_git_path"
  assert_path "${workflow##*/}:${job} target cache" "$block" target
  assert_key_regex "${workflow##*/}:${job} Cargo.lock cache key" "$block" \
    'runner\.os.*hashFiles.*Cargo\.lock'
}

assert_bun_cache() {
  local workflow="$1"
  local job="$2"
  local block
  block="$(step_block "$workflow" "$job" "Cache Bun install")"
  assert_cache_action "$workflow" "$job" "Cache Bun install"
  assert_path "${workflow##*/}:${job} Bun install cache" "$block" "$bun_install_cache_path"
  assert_key_regex "${workflow##*/}:${job} Bun lockfile cache key" "$block" \
    'runner\.os.*hashFiles.*bun\.lock'
}

assert_bun_cache "$ci_workflow" bindings
assert_bun_cache "$ci_workflow" bindings-live
assert_cargo_cache "$ci_workflow" rust
assert_cargo_cache "$ci_workflow" bindings-live
assert_cargo_cache "$ci_workflow" boot-parity-generic
assert_bun_cache "$bindings_workflow" publish
assert_cargo_cache "$bindings_workflow" publish

for job in rust boot-parity-generic; do
  assert_cache_action "$ci_workflow" "$job" "Cache fallbackswitch plugin build"
done

docker_step="$(step_block "$ci_workflow" cross-aarch64 "Build the aarch64 cross sysroot image")"
assert_executable_fragment "ci.yml:cross-aarch64 BuildKit cache source" "$docker_step" \
  '--cache-from type=gha'
assert_executable_fragment "ci.yml:cross-aarch64 BuildKit cache destination" "$docker_step" \
  '--cache-to type=gha,mode=max'

release_cache="$(step_block "$release_workflow" build "Cache cargo and reusable release targets")"
assert_cache_action "$release_workflow" build "Cache cargo and reusable release targets"
release_expected_paths=()
for path in \
  "$release_cargo_registry_path" \
  "$release_cargo_git_path" \
  'target/release/.fingerprint' \
  'target/release/build' \
  'target/release/deps' \
  'target/gst-plugins-rs-release/release/.fingerprint' \
  'target/gst-plugins-rs-release/release/build' \
  'target/gst-plugins-rs-release/release/deps'; do
  release_expected_paths+=("$path")
  assert_path "publish-release.yml:build missing cache path $path" "$release_cache" "$path"
done
if [[ "$(cache_paths <<<"$release_cache" | sort)" != "$(printf '%s\n' "${release_expected_paths[@]}" | sort)" ]]; then
  fail "publish-release.yml:build has an unbudgeted or duplicate cache path"
fi
assert_no_path "publish-release.yml:build must not cache expanded Cargo registry" "$release_cache" "$cargo_registry_path"
assert_no_path "publish-release.yml:build must not cache expanded Cargo git checkout" "$release_cache" "$cargo_git_path"
assert_no_path "publish-release.yml:build must not cache unbounded target/" "$release_cache" target
assert_no_path "publish-release.yml:build must not cache plugin source checkout" "$release_cache" 'target/gst-plugins-rs'
assert_key_regex "publish-release.yml:build complete release cache key" "$release_cache" \
  'runner\.os.*resolve-suite\.outputs\.suite.*matrix\.arch.*matrix\.rust_target.*rust_toolchain.*fingerprint.*hashFiles.*Cargo\.lock.*ceralive-srt\.env.*install-ceralive-srt\.sh.*resolve-suite\.outputs\.gst_plugins_rs_rev.*resolve-suite\.outputs\.gst_plugins_rs_commit'

checkout_step="$(step_block "$release_workflow" build "Prepare authoritative gst-plugins-rs checkout")"
assert_executable_command "publish-release.yml:build executable checkout verifier" "$checkout_step" \
  'bash ci/prepare-gst-plugins-rs-checkout.sh'
budget_step="$(step_block "$release_workflow" build "Enforce complete release cache budget")"
assert_exact_line "publish-release.yml:build cache budget must run after failures" "$budget_step" \
  "        if: always()"
assert_executable_command "publish-release.yml:build executable cache budget" "$budget_step" \
  'bash ci/enforce-release-cache-budget.sh'

assert_exact_line "publish-release.yml must serialize release cache writers" \
  "$(sed -n '/^concurrency:/,/^permissions:/p' "$release_workflow")" \
  "  group: ${expression_marker}{{ github.workflow }}-release-cache-serialized"
top_permissions="$(awk '/^permissions:$/ { active=1; next } active && /^[^ ]/ { exit } active && /^  [A-Za-z0-9_-]+:/ { print substr($0, 3) }' "$release_workflow")"
[[ "$top_permissions" == "contents: read" ]] || fail "publish-release.yml top-level permissions must be exactly contents: read"
[[ "$(grep -c '^permissions:' "$release_workflow")" -eq 1 ]] || fail "publish-release.yml must have one top-level permissions block"
release_triggers="$(awk '/^on:$/ { active=1; next } active && /^[^ ]/ { exit } active && /^  [A-Za-z0-9_-]+:/ { name=$1; sub(/:$/, "", name); print name }' "$release_workflow")"
[[ "$release_triggers" == "workflow_dispatch" ]] || fail "publish-release.yml triggers must be workflow_dispatch only"
permission_jobs="$(awk '/^  [A-Za-z0-9_-]+:/ { job=$1; sub(/:$/, "", job) } /^    permissions:/ { print job }' "$release_workflow")"
[[ "$permission_jobs" == $'cache-maintenance\ncache-finalize\nsign-and-publish' ]] || fail "publish-release.yml job permissions must belong only to quota and publish jobs"
actions_write_jobs="$(awk '/^  [A-Za-z0-9_-]+:/ { job=$1; sub(/:$/, "", job) } $0 == "      actions: write" { print job }' "$release_workflow")"
[[ "$actions_write_jobs" == $'cache-maintenance\ncache-finalize' ]] || fail "publish-release.yml actions: write must belong only to quota jobs"
build_block="$(job_block "$release_workflow" build)"
assert_exact_line "publish-release.yml:build must wait for pre-build cache maintenance" "$build_block" \
  "    needs: [release-source, resolve-suite, calculate-version, cache-maintenance]"
if [[ "$(grep -c '^          - arch:' <<<"$build_block")" -ne 2 ]]; then
  fail "publish-release.yml:build incoming cache budget requires exactly two matrix lanes"
fi
assert_quota_job cache-maintenance
assert_quota_job cache-finalize
finalize_block="$(job_block "$release_workflow" cache-finalize)"
assert_exact_line "publish-release.yml:cache-finalize must run after build failure" "$finalize_block" \
  "    if: ${expression_marker}{{ always() }}"
publish_block="$(job_block "$release_workflow" sign-and-publish)"
assert_exact_line "publish-release.yml:publish must wait for final cache reconciliation" "$publish_block" \
  "    needs: [release-source, resolve-suite, calculate-version, build, install-smoke, cache-finalize]"
resolve_block="$(job_block "$release_workflow" resolve-suite)"
assert_exact_line "publish-release.yml:resolve-suite must publish the suite as a job output" "$resolve_block" \
  "      suite: ${expression_marker}{{ steps.suite.outputs.suite }}"
assert_exact_line "publish-release.yml:build container must resolve the suite from that output" "$build_block" \
  "      image: debian:${expression_marker}{{ needs.resolve-suite.outputs.suite }}-slim"

if ((${#failures[@]} > 0)); then
  printf 'workflow cache contract failed:\n' >&2
  printf ' - %s\n' "${failures[@]}" >&2
  exit 1
fi

bash "$root/tests/ci/gst-plugins-rs-checkout-contract.sh"
bash "$root/tests/ci/release-cache-budget-contract.sh"
bash "$root/tests/ci/actions-cache-quota-contract.sh"
bash "$root/tests/ci/release-integrity-contract.sh"
python3 "$root/tests/ci/release-notes-contract.py"
python3 "$root/tests/ci/ci-summary-contract.py"
echo "workflow cache contract: PASS"
