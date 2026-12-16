#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
workflow=.github/workflows/publish-release.yml
mkdir -p "$tmp/.github/workflows" "$tmp/ci"
cp -R "$root/ci/cross" "$tmp/ci/"
GIT_MASTER=1 git init -q "$tmp"
failures=()

# Run the release gate against the real checkout before testing altered copies.
"$root/ci/cross/verify-srt-provenance.sh"

check_steps() {
  local label=$1 expected=$2 status=0 output
  {
    sed '/^      - name: Install pinned CeraLive SRT/,$d' "$root/$workflow"
    sed 's/^/      /'
    sed -n '/^      - name: Install Rust toolchain/,$p' "$root/$workflow"
  } >"$tmp/$workflow"
  output=$("$tmp/ci/cross/verify-srt-provenance.sh" 2>&1) || status=$?
  if [[ $status != "$expected" ]] ||
    [[ $expected == 1 && $output != 'SRT installer must use the matrix architecture via ARCH' ]]; then
    failures+=("$label: expected exit $expected, got $status: $output")
  fi
}

check_steps bare-dash-wrong 1 <<'YAML'
- run: echo setup
  name: Install pinned CeraLive SRT build/runtime contract
  env:
    ARCH: ${{ matrix.arch }}
-
  name: Actual install
  env:
    ARCH: arm64
  run: ci/cross/install-ceralive-srt.sh "${ARCH}"
YAML
check_steps bare-dash-unbound 1 <<'YAML'
- run: echo setup
  name: Install pinned CeraLive SRT build/runtime contract
  env:
    ARCH: ${{ matrix.arch }}
-
  name: Actual install
  run: ci/cross/install-ceralive-srt.sh "${ARCH}"
YAML

check_steps wrong-matrix-field 1 <<'YAML'
- env:
    ARCH: ${{ matrix.triple }}
  run: ci/cross/install-ceralive-srt.sh "${ARCH}"
YAML
check_steps hardcoded-argument 1 <<'YAML'
- env:
    ARCH: ${{ matrix.arch }}
  run: ci/cross/install-ceralive-srt.sh "arm64"
YAML
check_steps unquoted-argument 1 <<'YAML'
- env:
    ARCH: ${{ matrix.arch }}
  run: ci/cross/install-ceralive-srt.sh ${ARCH}
YAML
check_steps dash-with-key 1 <<'YAML'
- env:
    ARCH: ${{ matrix.arch }}
  run: echo setup
- run: ci/cross/install-ceralive-srt.sh "${ARCH}"
YAML
check_steps bare-dash-comments 0 <<'YAML'
- # install
  env:
    ARCH: ${{ matrix.arch }}
  # The binding belongs to this step.
  run: ci/cross/install-ceralive-srt.sh "${ARCH}"
YAML
check_steps bare-dash 0 <<'YAML'
-
  run: ci/cross/install-ceralive-srt.sh "${ARCH}"
  env:
    ARCH: ${{ matrix.arch }}
YAML
check_steps explicit-keys-folded 0 <<'YAML'
- ? env
  : {ARCH: '${{ matrix.arch }}'}
  ? run
  : >-
    ci/cross/install-ceralive-srt.sh
    "${ARCH}"
YAML
check_steps wrong-alias 1 <<'YAML'
- run: echo setup
  env: &wrong {ARCH: amd64}
- env: *wrong
  run: ci/cross/install-ceralive-srt.sh "${ARCH}"
YAML
check_steps run-first-quoted-keys 0 <<'YAML'
- "run": |
    ci/cross/install-ceralive-srt.sh "${ARCH}"
  'env':
    "ARCH": '${{ matrix.arch }}'
YAML
check_steps quoted-keys-wrong 1 <<'YAML'
- 'run': ci/cross/install-ceralive-srt.sh "${ARCH}"
  "env":
    'ARCH': amd64
YAML
check_steps flow-mapping 0 <<'YAML'
- {env: {ARCH: '${{ matrix.arch }}'}, run: 'ci/cross/install-ceralive-srt.sh "${ARCH}"'}
YAML
check_steps flow-split 1 <<'YAML'
- {run: echo setup, env: {ARCH: '${{ matrix.arch }}'}}
- {run: 'ci/cross/install-ceralive-srt.sh "${ARCH}"'}
YAML
check_steps duplicate-installer 1 <<'YAML'
- env: {ARCH: '${{ matrix.arch }}'}
  run: ci/cross/install-ceralive-srt.sh "${ARCH}"
- run: ci/cross/install-ceralive-srt.sh "arm64"
YAML
check_steps commented-installer 1 <<'YAML'
- env:
    ARCH: ${{ matrix.arch }}
  # run: ci/cross/install-ceralive-srt.sh "${ARCH}"
  run: echo setup
YAML

if ((${#failures[@]})); then
  printf '%s\n' "${failures[@]}" >&2
  exit 1
fi
echo 'SRT provenance contract: PASS'
