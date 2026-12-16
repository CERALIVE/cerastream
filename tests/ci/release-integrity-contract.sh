#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
workflow="$root/.github/workflows/publish-release.yml"
integrity_check="$root/ci/check-release-integrity.sh"
expression_marker='$'
failures=()

fail() {
  failures+=("$1")
}

job_block() {
  local job="$1"
  awk -v wanted="$job" '
    /^  [A-Za-z0-9_-]+:/ {
      current = $1
      sub(/:$/, "", current)
      in_job = current == wanted
    }
    in_job { print }
  ' "$workflow"
}

assert_exact_line() {
  local label="$1"
  local block="$2"
  local expected="$3"
  grep -Fxq -- "$expected" <<<"$block" || fail "$label"
}

assert_fragment() {
  local label="$1"
  local block="$2"
  local expected="$3"
  grep -Fq -- "$expected" <<<"$block" || fail "$label"
}

assert_step_order() {
  local first="$1"
  local second="$2"
  local first_line
  local second_line
  first_line="$(grep -nF -- "      - name: $first" "$workflow" | cut -d: -f1 || true)"
  second_line="$(grep -nF -- "      - name: $second" "$workflow" | cut -d: -f1 || true)"
  if [[ -z "$first_line" || -z "$second_line" || "$first_line" -ge "$second_line" ]]; then
    fail "publish-release.yml must run '$first' before '$second'"
  fi
}

release_source="$(job_block release-source)"
build="$(job_block build)"
publish="$(job_block sign-and-publish)"
source_step="$(awk '
  /^      - / { in_step = $0 == "      - name: Verify canonical main source" }
  in_step { print }
' <<<"$release_source")"
source_run="$(awk '
  /^        run: \|$/ { in_run = 1; next }
  in_run && /^          / { print substr($0, 11); next }
  in_run && NF { exit }
' <<<"$source_step")"

assert_exact_line "release-source must publish the validated SHA" "$release_source" \
  "      source_sha: ${expression_marker}{{ steps.source.outputs.source_sha }}"
assert_fragment "release-source must execute the source-identity guard" "$release_source" \
  "bash ci/check-release-integrity.sh source"
assert_exact_line "source step must bind the event ref" "$source_step" \
  "          EVENT_REF: ${expression_marker}{{ github.ref }}"
assert_exact_line "source step must bind the event SHA" "$source_step" \
  "          EVENT_SHA: ${expression_marker}{{ github.sha }}"
assert_exact_line "source step must bind the approved SHA input" "$source_step" \
  "          APPROVED_SHA: ${expression_marker}{{ inputs.approved_sha }}"
assert_fragment "source step must pass the quoted approved SHA as the fourth argument" "$source_run" \
  "\"\${EVENT_REF}\" \"\${EVENT_SHA}\" origin/main \"\${APPROVED_SHA}\""
interpolates_approval=false
if grep -Eq '\$\{\{[[:space:]]*inputs\.approved_sha[[:space:]]*\}\}' <<<"$source_run"; then
  interpolates_approval=true
  fail "source step must not interpolate approved_sha into run"
fi
assert_exact_line "build must wait for release-source" "$build" \
  "    needs: [release-source, resolve-suite, calculate-version, cache-maintenance]"
assert_exact_line "build must pass the validated SHA into build.rs" "$build" \
  "      CERASTREAM_RELEASE_SHA: ${expression_marker}{{ needs.release-source.outputs.source_sha }}"
assert_exact_line "build must checkout the validated SHA" "$build" \
  "          ref: ${expression_marker}{{ needs.release-source.outputs.source_sha }}"
assert_fragment "build must persist checkout trust outside actions/checkout's temporary HOME" "$build" \
  "git config --global --add safe.directory \"\${GITHUB_WORKSPACE}\""
assert_fragment "build must prove the trusted checkout still matches the validated SHA" "$build" \
  "test \"\$(git rev-parse --verify HEAD)\" = \"\${CERASTREAM_RELEASE_SHA}\""
assert_fragment "build must verify the binary version and stamped SHA" "$build" \
  "bash ci/check-release-integrity.sh version"
assert_fragment "publish must require immutable release policy" "$publish" \
  "bash ci/check-release-integrity.sh policy"
assert_fragment "publish must claim the release tag atomically" "$publish" \
  "gh api --method POST \"repos/\${GITHUB_REPOSITORY}/git/refs\""
assert_fragment "publish must create a new release without action reuse semantics" "$publish" \
  "args=(release create \"\${TAG}\""
assert_fragment "draft creation must require the remotely claimed tag" "$publish" \
  "--draft --title"
assert_fragment "draft creation must verify the remotely claimed tag" "$publish" \
  "--verify-tag"
assert_fragment "publish must refuse an existing release before asset upload" "$publish" \
  "if gh release view \"\${TAG}\""
if [[ "$(grep -c "if gh release view \"\${TAG}\"" <<<"$publish")" -ne 2 ]]; then
  fail "publish must refuse an existing release before tag claim and again before upload"
fi
assert_fragment "publish must download the draft assets for verification" "$publish" \
  "gh release download \"\${TAG}\""
assert_fragment "publish must byte-compare every downloaded draft asset" "$publish" \
  "cmp -s \"\${local_asset}\" \"\${remote_asset}\""
assert_fragment "publish must verify the claimed tag target" "$publish" \
  "bash ci/check-release-integrity.sh tag"
if [[ "$(grep -c 'bash ci/check-release-integrity.sh tag' <<<"$publish")" -ne 3 ]]; then
  fail "publish must verify the tag after claim, while draft, and after publication"
fi
assert_fragment "publish must expose only the verified draft" "$publish" \
  "gh release edit \"\${TAG}\" --draft=false"
if grep -Fq "softprops/action-gh-release" <<<"$publish"; then
  fail "publish must not use release-action semantics that reuse an existing release"
fi
if grep -Fq -- "--clobber" <<<"$publish"; then
  fail "publish must never overwrite an existing release asset"
fi
assert_step_order "Verify immutable release policy" "Claim release tag atomically"
assert_step_order "Persist checkout trust for build scripts" "Build cerastream (release, native"
assert_step_order "Create packages" "Smoke the packaged artifact"
assert_step_order "Smoke the packaged artifact" "Upload artifact"
assert_fragment "build must check the packaged notices" "$build" \
  "bash tests/ci/release-notices-contract.sh \"\${deb}\""
assert_step_order "Verify immutable release policy" "Refuse occupied release namespace before tag claim"
assert_step_order "Refuse occupied release namespace before tag claim" "Claim release tag atomically"
assert_step_order "Claim release tag atomically" "Create new draft GitHub Release"
assert_step_order "Create new draft GitHub Release" "Verify draft release provenance"
assert_step_order "Verify draft release provenance" "Verify exact draft release assets"
assert_step_order "Verify exact draft release assets" "Publish verified GitHub Release"
assert_step_order "Publish verified GitHub Release" "Verify published release provenance"
assert_step_order "Verify published release provenance" "Trigger centralized APT reindex"

if [[ ! -x "$integrity_check" ]]; then
  fail "ci/check-release-integrity.sh must exist and be executable"
else
  fixture="$root/.release-integrity-contract.$$"
  trap 'rm -rf "$fixture"' EXIT
  git init -q -b main "$fixture"
  printf 'base\n' >"$fixture/source.txt"
  git -C "$fixture" add source.txt
  git -C "$fixture" -c user.name=CeraLive -c user.email=ci@ceralive.tv commit -qm base
  base_sha="$(git -C "$fixture" rev-parse HEAD)"

  git -C "$fixture" switch -qc feature
  printf 'feature\n' >>"$fixture/source.txt"
  git -C "$fixture" add source.txt
  git -C "$fixture" -c user.name=CeraLive -c user.email=ci@ceralive.tv commit -qm feature
  feature_sha="$(git -C "$fixture" rev-parse HEAD)"

  git -C "$fixture" switch -q main
  printf 'main\n' >>"$fixture/source.txt"
  git -C "$fixture" add source.txt
  git -C "$fixture" -c user.name=CeraLive -c user.email=ci@ceralive.tv commit -qm main
  main_sha="$(git -C "$fixture" rev-parse HEAD)"

  run_check() {
    (cd "$fixture" && "$integrity_check" "$@")
  }

  if ! run_check source refs/heads/main "$main_sha" refs/heads/main >/dev/null 2>&1; then
    fail "source guard must accept the exact canonical main HEAD"
  fi
  if ! output="$(run_check source refs/heads/main "$main_sha" refs/heads/main "$main_sha" 2>&1)" ||
     [[ "$output" != "$main_sha" ]]; then
    fail "source guard must accept a matching approved SHA, got: $output"
  fi
  expect_source_rejection() {
    local label="$1" expected="$2" output status=0
    shift 2
    output="$("$@" 2>&1)" || status=$?
    if [[ "$status" != 1 || "$output" != "::error::release integrity: $expected" ]]; then
      fail "$label: expected exit 1 and '$expected'; got exit $status: $output"
    fi
  }
  mismatch="release commit ${main_sha} is not the approved ${base_sha}"
  malformed='not a sha'
  bad_format="approved SHA must be a canonical 40-character lowercase commit SHA, got '${malformed}'"
  expect_source_rejection "source guard must reject a mismatched approval" "$mismatch" \
    run_check source refs/heads/main "$main_sha" refs/heads/main "$base_sha"
  expect_source_rejection "source guard must reject a malformed approval" "$bad_format" \
    run_check source refs/heads/main "$main_sha" refs/heads/main "$malformed"

  # Exercise the actual step against the fixture as its own local origin.
  if [[ "$interpolates_approval" == false ]]; then
    GIT_MASTER=1 git -C "$fixture" config remote.origin.url .
    mkdir "$fixture/ci"
    cp "$integrity_check" "$fixture/ci/"
    printf '/ci/\n' >>"$fixture/.git/info/exclude"
    step_output="$fixture/.git/release-source-output"
    run_source_step() {
      (cd "$fixture" && EVENT_REF=refs/heads/main EVENT_SHA="$main_sha" \
        APPROVED_SHA="$1" GITHUB_OUTPUT="$step_output" GIT_ALLOW_PROTOCOL=file \
        bash -e -c "$source_run")
    }
    for approval in "$main_sha" ''; do
      : >"$step_output"
      if ! output="$(run_source_step "$approval" 2>&1)" ||
         [[ "$(<"$step_output")" != "source_sha=$main_sha" ]]; then
        fail "source step must export the event SHA with approval '$approval', got: $output"
      fi
    done
    : >"$step_output"
    for rejection in mismatch malformed; do
      if [[ "$rejection" == mismatch ]]; then
        approval="$base_sha"
        error="$mismatch"
      else
        approval="$malformed"
        error="$bad_format"
      fi
      # Fetch may write a status line on stderr; assert the guard's diagnostic separately.
      status=0
      output="$(run_source_step "$approval" 2>&1)" || status=$?
      if [[ "$status" != 1 || -s "$step_output" ]] ||
         ! grep -Fxq "::error::release integrity: $error" <<<"$output"; then
        fail "source step must reject $rejection without exporting a SHA; got exit $status: $output"
      fi
    done
  fi

  git -C "$fixture" switch -q --detach "$base_sha"
  if ! run_check source refs/heads/main "$base_sha" refs/heads/main >/dev/null 2>&1; then
    fail "source guard must accept a dispatched main SHA still reachable from a newer main"
  fi
  if run_check source refs/heads/feature "$base_sha" refs/heads/main >/dev/null 2>&1; then
    fail "source guard must reject a non-canonical dispatch ref"
  fi
  if run_check source refs/heads/main "$main_sha" refs/heads/main >/dev/null 2>&1; then
    fail "source guard must reject a checkout that differs from the event SHA"
  fi

  git -C "$fixture" switch -q feature
  if run_check source refs/heads/main "$feature_sha" refs/heads/main >/dev/null 2>&1; then
    fail "source guard must reject a feature commit that is not reachable from main"
  fi

  git -C "$fixture" switch -q main
  printf 'dirty\n' >>"$fixture/source.txt"
  if run_check source refs/heads/main "$main_sha" refs/heads/main >/dev/null 2>&1; then
    fail "source guard must reject a dirty checkout"
  fi
  git -C "$fixture" restore source.txt

  if run_check source refs/heads/main "${main_sha:0:7}" refs/heads/main >/dev/null 2>&1; then
    fail "source guard must reject an abbreviated event SHA"
  fi

  git -C "$fixture" tag v2026.8.7 "$main_sha"
  if ! run_check tag v2026.8.7 "$main_sha" >/dev/null 2>&1; then
    fail "tag guard must accept a tag at the built SHA"
  fi
  if run_check tag v2026.8.7 "$base_sha" >/dev/null 2>&1; then
    fail "tag guard must reject a tag at a different SHA"
  fi
  if run_check tag v2026.8.8 "$main_sha" >/dev/null 2>&1; then
    fail "tag guard must reject a missing tag"
  fi
  if run_check tag v2026.8.7 HEAD >/dev/null 2>&1; then
    fail "tag guard must reject a revision expression in place of a canonical SHA"
  fi

  short_sha="${main_sha:0:7}"
  cat >"$fixture/version-good" <<EOF
#!/usr/bin/env bash
printf '%s\n' 'cerastream 2026.8.7+${short_sha}'
EOF
  cat >"$fixture/version-unknown" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' 'cerastream 2026.8.7+unknown'
EOF
  cat >"$fixture/version-wrong-sha" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' 'cerastream 2026.8.7+0000000'
EOF
  chmod +x "$fixture"/version-*

  if ! run_check version "$fixture/version-good" 2026.8.7 "$main_sha" >/dev/null 2>&1; then
    fail "version guard must accept the exact CalVer and built SHA"
  fi
  if run_check version "$fixture/version-unknown" 2026.8.7 "$main_sha" >/dev/null 2>&1; then
    fail "version guard must reject +unknown"
  fi
  if run_check version "$fixture/version-wrong-sha" 2026.8.7 "$main_sha" >/dev/null 2>&1; then
    fail "version guard must reject a different stamped SHA"
  fi
  if run_check version "$fixture/version-good" 2026.8.6 "$main_sha" >/dev/null 2>&1; then
    fail "version guard must reject a different CalVer"
  fi
  if run_check version "$fixture/version-good" 2026.8.7 HEAD >/dev/null 2>&1; then
    fail "version guard must reject a revision expression in place of a canonical SHA"
  fi

  mkdir -p "$fixture/bin"
  cat >"$fixture/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
endpoint="${2:-}"
query="${4:-}"
case "$endpoint" in
  repos/CERALIVE/cerastream/immutable-releases)
    printf '%s\n' "${FAKE_IMMUTABLE:-true}"
    ;;
  repos/CERALIVE/cerastream/rulesets)
    printf '%s\n' "${FAKE_RULESET_ID-42}"
    ;;
  repos/CERALIVE/cerastream/rulesets/42)
    case "$query" in
      *'refs/tags/v*'*) printf '%s\n' "${FAKE_INCLUDE_RELEASE_TAGS:-true}" ;;
      *deletion*) printf '%s\n' "${FAKE_PREVENTS_DELETION:-true}" ;;
      *non_fast_forward*) printf '%s\n' "${FAKE_PREVENTS_FORCE_UPDATE:-true}" ;;
      *bypass_actors*) printf '%s\n' "${FAKE_BYPASS_COUNT:-0}" ;;
      *) exit 2 ;;
    esac
    ;;
  *) exit 2 ;;
esac
EOF
  chmod +x "$fixture/bin/gh"

  run_policy() {
    PATH="$fixture/bin:$PATH" "$integrity_check" policy CERALIVE/cerastream
  }

  if ! run_policy >/dev/null 2>&1; then
    fail "policy guard must accept immutable releases plus an active no-bypass v* tag ruleset"
  fi
  if FAKE_IMMUTABLE=false run_policy >/dev/null 2>&1; then
    fail "policy guard must reject mutable releases"
  fi
  if FAKE_RULESET_ID="" run_policy >/dev/null 2>&1; then
    fail "policy guard must reject a missing release-tag ruleset"
  fi
  if FAKE_INCLUDE_RELEASE_TAGS=false run_policy >/dev/null 2>&1; then
    fail "policy guard must reject a ruleset that does not include refs/tags/v*"
  fi
  if FAKE_PREVENTS_DELETION=false run_policy >/dev/null 2>&1; then
    fail "policy guard must reject deletable release tags"
  fi
  if FAKE_PREVENTS_FORCE_UPDATE=false run_policy >/dev/null 2>&1; then
    fail "policy guard must reject force-updatable release tags"
  fi
  if FAKE_BYPASS_COUNT=1 run_policy >/dev/null 2>&1; then
    fail "policy guard must reject release-tag protection bypass actors"
  fi
  if PATH="$fixture/bin:$PATH" "$integrity_check" policy invalid-repository >/dev/null 2>&1; then
    fail "policy guard must reject an invalid GitHub repository name"
  fi

  cat >"$fixture/bin/pkg-config" <<'EOF'
#!/usr/bin/env bash
[[ "$*" == "--variable=pluginsdir gstreamer-1.0" ]] || exit 1
printf '/usr/lib/gstreamer-1.0\n'
EOF
  chmod +x "$fixture/bin/pkg-config"
  build_script="$fixture/cerastream-build-script"
  if ! rustc --edition=2021 "$root/crates/cerastream/build.rs" -o "$build_script"; then
    fail "build.rs must compile as a standalone Cargo build script"
  else
    if build_output="$(cd "$fixture" && PATH="$fixture/bin:$PATH" CERASTREAM_RELEASE_SHA="$main_sha" "$build_script" 2>&1)"; then
      grep -Fq "cargo:rustc-env=CERASTREAM_GIT_SHA=${short_sha}" <<<"$build_output" ||
        fail "build.rs must stamp the validated release SHA"
    else
      fail "build.rs must accept the release SHA that equals git HEAD"
    fi

    if (cd "$fixture" && PATH="$fixture/bin:$PATH" CERASTREAM_RELEASE_SHA="$base_sha" "$build_script") >/dev/null 2>&1; then
      fail "build.rs must reject a release SHA that differs from git HEAD"
    fi
    if (cd / && PATH="$fixture/bin:$PATH" CERASTREAM_RELEASE_SHA="$main_sha" "$build_script") >/dev/null 2>&1; then
      fail "build.rs must reject a release build when git HEAD cannot be resolved"
    fi
    if build_output="$(cd / && env -u CERASTREAM_RELEASE_SHA PATH="$fixture/bin:$PATH" "$build_script" 2>&1)"; then
      grep -Fq "cargo:rustc-env=CERASTREAM_GIT_SHA=unknown" <<<"$build_output" ||
        fail "build.rs must retain the unknown fallback for non-release builds"
    else
      fail "build.rs must permit a non-release build outside a git checkout"
    fi
  fi
fi

if ((${#failures[@]} > 0)); then
  printf 'release integrity contract failed:\n' >&2
  printf ' - %s\n' "${failures[@]}" >&2
  exit 1
fi

echo "release integrity contract: PASS"
