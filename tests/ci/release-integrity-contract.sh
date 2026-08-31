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

assert_exact_line "release-source must publish the validated SHA" "$release_source" \
  "      source_sha: ${expression_marker}{{ steps.source.outputs.source_sha }}"
assert_fragment "release-source must execute the source-identity guard" "$release_source" \
  "bash ci/check-release-integrity.sh source"
assert_exact_line "build must wait for release-source" "$build" \
  "    needs: [release-source, resolve-suite, calculate-version, cache-maintenance]"
assert_exact_line "build must pass the validated SHA into build.rs" "$build" \
  "      CERASTREAM_RELEASE_SHA: ${expression_marker}{{ needs.release-source.outputs.source_sha }}"
assert_exact_line "build must checkout the validated SHA" "$build" \
  "          ref: ${expression_marker}{{ needs.release-source.outputs.source_sha }}"
assert_fragment "build must verify the binary version and stamped SHA" "$build" \
  "bash ci/check-release-integrity.sh version"
assert_exact_line "publish must create the tag at the built SHA" "$publish" \
  "          target_commitish: ${expression_marker}{{ needs.release-source.outputs.source_sha }}"
assert_exact_line "release must remain a draft until its tag is verified" "$publish" \
  "          draft: true"
assert_fragment "publish must verify the created tag target" "$publish" \
  "bash ci/check-release-integrity.sh tag"
assert_fragment "publish must expose only the verified draft" "$publish" \
  'gh release edit "${TAG}" --draft=false'
assert_step_order "Create draft GitHub Release" "Verify release tag target"
assert_step_order "Verify release tag target" "Publish verified GitHub Release"
assert_step_order "Publish verified GitHub Release" "Trigger centralized APT reindex"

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

  build_script="$fixture/cerastream-build-script"
  if ! rustc --edition=2021 "$root/crates/cerastream/build.rs" -o "$build_script"; then
    fail "build.rs must compile as a standalone Cargo build script"
  else
    if build_output="$(cd "$fixture" && CERASTREAM_RELEASE_SHA="$main_sha" "$build_script" 2>&1)"; then
      grep -Fq "cargo:rustc-env=CERASTREAM_GIT_SHA=${short_sha}" <<<"$build_output" ||
        fail "build.rs must stamp the validated release SHA"
    else
      fail "build.rs must accept the release SHA that equals git HEAD"
    fi

    if (cd "$fixture" && CERASTREAM_RELEASE_SHA="$base_sha" "$build_script") >/dev/null 2>&1; then
      fail "build.rs must reject a release SHA that differs from git HEAD"
    fi
    if (cd / && CERASTREAM_RELEASE_SHA="$main_sha" "$build_script") >/dev/null 2>&1; then
      fail "build.rs must reject a release build when git HEAD cannot be resolved"
    fi
    if build_output="$(cd / && env -u CERASTREAM_RELEASE_SHA "$build_script" 2>&1)"; then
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
