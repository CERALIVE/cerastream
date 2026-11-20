#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat >&2 <<'EOF'
Usage:
  ci/check-release-integrity.sh source <event-ref> <event-sha> <canonical-ref> [<approved-sha>]
  ci/check-release-integrity.sh tag <tag> <expected-sha>
  ci/check-release-integrity.sh version <binary> <expected-version> <expected-sha>
  ci/check-release-integrity.sh policy <owner/repository>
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

canonical_commit_sha() {
  local revision="$1"
  local resolved

  [[ "$revision" =~ ^[0-9a-f]{40}$ ]] ||
    die "expected a canonical 40-character lowercase commit SHA, got '${revision}'"
  resolved="$(commit_sha "$revision")"
  [[ "$resolved" == "$revision" ]] ||
    die "commit SHA '${revision}' resolved unexpectedly to '${resolved}'"
  printf '%s\n' "$resolved"
}

check_source() {
  (($# == 3 || $# == 4)) || usage
  local event_ref="$1"
  local event_sha="$2"
  local canonical_ref="$3"
  local approved_sha="${4:-}"
  local head_sha
  local dispatched_sha

  [[ "$event_ref" == "refs/heads/main" ]] ||
    die "publishing requires refs/heads/main; dispatch selected '${event_ref}'"

  head_sha="$(commit_sha HEAD)"
  dispatched_sha="$(canonical_commit_sha "$event_sha")"
  if [[ -n "$approved_sha" ]]; then
    [[ "$approved_sha" =~ ^[0-9a-f]{40}$ ]] ||
      die "approved SHA must be a canonical 40-character lowercase commit SHA, got '${approved_sha}'"
    [[ "$approved_sha" == "$dispatched_sha" ]] ||
      die "release commit ${dispatched_sha} is not the approved ${approved_sha}"
  fi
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
  built_sha="$(canonical_commit_sha "$expected_sha")"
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
  built_sha="$(canonical_commit_sha "$expected_sha")"
  expected="cerastream ${expected_version}+${built_sha:0:7}"
  actual="$($binary --version)" || die "${binary} --version failed"
  [[ "$actual" == "$expected" ]] ||
    die "binary version is '${actual}', expected '${expected}'"

  printf '%s\n' "$actual"
}

check_policy() {
  (($# == 1)) || usage
  local repository="$1"
  local immutable
  local ruleset_ids
  local ruleset_id
  local include_release_tags
  local prevents_deletion
  local prevents_force_update
  local bypass_count

  [[ "$repository" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] ||
    die "invalid GitHub repository '${repository}'"
  command -v gh >/dev/null 2>&1 || die "gh is required to verify release policy"

  immutable="$(gh api "repos/${repository}/immutable-releases" --jq '.enabled')" ||
    die "cannot read immutable-release policy for ${repository}"
  [[ "$immutable" == "true" ]] ||
    die "immutable releases are not enabled for ${repository}"

  ruleset_ids="$(gh api "repos/${repository}/rulesets" \
    --jq '.[] | select(.name == "Immutable release tags" and .target == "tag" and .enforcement == "active") | .id')" ||
    die "cannot read release-tag rulesets for ${repository}"
  [[ -n "$ruleset_ids" && "$ruleset_ids" != *$'\n'* ]] ||
    die "${repository} must have exactly one active tag ruleset named 'Immutable release tags'"
  ruleset_id="$ruleset_ids"

  include_release_tags="$(gh api "repos/${repository}/rulesets/${ruleset_id}" \
    --jq '.conditions.ref_name.include | index("refs/tags/v*") != null')" ||
    die "cannot inspect release-tag ruleset ${ruleset_id}"
  prevents_deletion="$(gh api "repos/${repository}/rulesets/${ruleset_id}" \
    --jq '[.rules[].type] | index("deletion") != null')" ||
    die "cannot inspect release-tag ruleset ${ruleset_id}"
  prevents_force_update="$(gh api "repos/${repository}/rulesets/${ruleset_id}" \
    --jq '[.rules[].type] | index("non_fast_forward") != null')" ||
    die "cannot inspect release-tag ruleset ${ruleset_id}"
  bypass_count="$(gh api "repos/${repository}/rulesets/${ruleset_id}" \
    --jq '.bypass_actors | length')" ||
    die "cannot inspect release-tag ruleset ${ruleset_id}"

  [[ "$include_release_tags" == "true" ]] ||
    die "release-tag ruleset ${ruleset_id} does not include refs/tags/v*"
  [[ "$prevents_deletion" == "true" ]] ||
    die "release-tag ruleset ${ruleset_id} does not prevent deletion"
  [[ "$prevents_force_update" == "true" ]] ||
    die "release-tag ruleset ${ruleset_id} does not prevent force updates"
  [[ "$bypass_count" == "0" ]] ||
    die "release-tag ruleset ${ruleset_id} has bypass actors"

  printf 'immutable releases + protected release tags: %s (ruleset %s)\n' \
    "$repository" "$ruleset_id"
}

mode="${1:-}"
[[ -n "$mode" ]] || usage
shift

case "$mode" in
  source) check_source "$@" ;;
  tag) check_tag "$@" ;;
  version) check_version "$@" ;;
  policy) check_policy "$@" ;;
  *) usage ;;
esac
