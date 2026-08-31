#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat >&2 <<'EOF'
Usage:
  ci/check-release-integrity.sh source <event-ref> <event-sha> <canonical-ref>
  ci/check-release-integrity.sh tag <tag> <expected-sha>
  ci/check-release-integrity.sh version <binary> <expected-version> <expected-sha>
EOF
  exit 2
}

die() {
  printf '::error::release integrity: %s\n' "$*" >&2
  exit 1
}

commit_sha() {
  local revision="$1"
  git rev-parse --verify "${revision}^{commit}" 2>/dev/null ||
    die "cannot resolve '${revision}' to a commit"
}

check_source() {
  (($# == 3)) || usage
  local event_ref="$1"
  local event_sha="$2"
  local canonical_ref="$3"
  local head_sha
  local dispatched_sha

  [[ "$event_ref" == "refs/heads/main" ]] ||
    die "publishing requires refs/heads/main; dispatch selected '${event_ref}'"

  head_sha="$(commit_sha HEAD)"
  dispatched_sha="$(commit_sha "$event_sha")"
  [[ "$head_sha" == "$dispatched_sha" ]] ||
    die "checkout HEAD ${head_sha} does not equal dispatched SHA ${dispatched_sha}"

  commit_sha "$canonical_ref" >/dev/null
  git merge-base --is-ancestor "$head_sha" "$canonical_ref" ||
    die "dispatched SHA ${head_sha} is not reachable from canonical ${canonical_ref}"

  [[ -z "$(git status --porcelain --untracked-files=normal)" ]] ||
    die "release source checkout is dirty"

  printf '%s\n' "$head_sha"
}

check_tag() {
  (($# == 2)) || usage
  local tag="$1"
  local expected_sha="$2"
  local tag_sha
  local built_sha

  tag_sha="$(commit_sha "refs/tags/${tag}")"
  built_sha="$(commit_sha "$expected_sha")"
  [[ "$tag_sha" == "$built_sha" ]] ||
    die "tag ${tag} points at ${tag_sha}, but the artifacts were built from ${built_sha}"

  printf '%s -> %s\n' "$tag" "$tag_sha"
}

check_version() {
  (($# == 3)) || usage
  local binary="$1"
  local expected_version="$2"
  local expected_sha="$3"
  local built_sha
  local expected
  local actual

  [[ -x "$binary" ]] || die "version subject '${binary}' is not executable"
  built_sha="$(commit_sha "$expected_sha")"
  expected="cerastream ${expected_version}+${built_sha:0:7}"
  actual="$($binary --version)" || die "${binary} --version failed"
  [[ "$actual" == "$expected" ]] ||
    die "binary version is '${actual}', expected '${expected}'"

  printf '%s\n' "$actual"
}

mode="${1:-}"
[[ -n "$mode" ]] || usage
shift

case "$mode" in
  source) check_source "$@" ;;
  tag) check_tag "$@" ;;
  version) check_version "$@" ;;
  *) usage ;;
esac
