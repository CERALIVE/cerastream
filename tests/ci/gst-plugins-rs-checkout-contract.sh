#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
prepare="$root/ci/prepare-gst-plugins-rs-checkout.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

git_init() {
  git init -q "$1"
  git -C "$1" config user.name "Contract Test"
  git -C "$1" config user.email "contract@example.invalid"
}

source_repo="$tmp/source"
remote_repo="$tmp/upstream.git"
git_init "$source_repo"
printf 'authoritative\n' >"$source_repo/payload"
printf 'ignored-poison\n' >"$source_repo/.gitignore"
git -C "$source_repo" add payload .gitignore
git -C "$source_repo" commit -qm authoritative
authoritative_commit="$(git -C "$source_repo" rev-parse HEAD)"
git -C "$source_repo" tag -a gstreamer-1.22.12 -m pinned
git clone -q --bare "$source_repo" "$remote_repo"

run_prepare() {
  GST_PLUGINS_RS_REPOSITORY="$remote_repo" \
    GST_PLUGINS_RS_REV="gstreamer-1.22.12" \
    GST_PLUGINS_RS_COMMIT="$authoritative_commit" \
    GPRS_DIR="$1" \
    bash "$prepare"
}

good="$tmp/good"
git clone -q "$remote_repo" "$good"
git -C "$good" checkout -q "$authoritative_commit"
run_prepare "$good"
test "$(git -C "$good" rev-parse HEAD)" = "$authoritative_commit"

printf 'poisoned tracked content\n' >"$good/payload"
printf 'poisoned untracked content\n' >"$good/untracked-poison"
printf 'poisoned ignored content\n' >"$good/ignored-poison"
git -C "$good" add payload
run_prepare "$good"
test "$(<"$good/payload")" = "authoritative"
test ! -e "$good/untracked-poison"
test ! -e "$good/ignored-poison"
test -z "$(git -C "$good" status --porcelain=v1 --untracked-files=all --ignored=matching)"

forged="$tmp/forged"
git_init "$forged"
printf 'arbitrary\n' >"$forged/payload"
git -C "$forged" add payload
git -C "$forged" commit -qm arbitrary
git -C "$forged" tag -a gstreamer-1.22.12 -m forged
forged_commit="$(git -C "$forged" rev-parse HEAD)"
run_prepare "$forged"
test "$forged_commit" != "$authoritative_commit"
test "$(git -C "$forged" rev-parse HEAD)" = "$authoritative_commit"

if GST_PLUGINS_RS_REPOSITORY="$remote_repo" \
  GST_PLUGINS_RS_REV="gstreamer-1.22.12" \
  GST_PLUGINS_RS_COMMIT="0000000000000000000000000000000000000000" \
  GPRS_DIR="$good" bash "$prepare" >/dev/null 2>&1; then
  echo "expected mismatched immutable pin to fail closed" >&2
  exit 1
fi

if GST_PLUGINS_RS_REPOSITORY="$tmp/offline.git" \
  GST_PLUGINS_RS_REV="gstreamer-1.22.12" \
  GST_PLUGINS_RS_COMMIT="$authoritative_commit" \
  GPRS_DIR="$good" bash "$prepare" >/dev/null 2>&1; then
  echo "expected unavailable authoritative remote to fail closed" >&2
  exit 1
fi

printf 'offline poison\n' >"$good/payload"
if GST_PLUGINS_RS_REPOSITORY="$tmp/offline.git" \
  GST_PLUGINS_RS_REV="gstreamer-1.22.12" \
  GST_PLUGINS_RS_COMMIT="$authoritative_commit" \
  GPRS_DIR="$good" bash "$prepare" >/dev/null 2>&1; then
  echo "expected dirty checkout without authoritative remote to fail closed" >&2
  exit 1
fi
test "$(<"$good/payload")" = "offline poison"

echo "gst-plugins-rs checkout contract: PASS"
