#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -z "${GST_PLUGINS_RS_REV:-}" || -z "${GST_PLUGINS_RS_COMMIT:-}" ]]; then
  # shellcheck source=ci/cross/target-suite-lib.sh
  source "${here}/cross/target-suite-lib.sh"
  GST_PLUGINS_RS_REV="$(target_suite_default GST_PLUGINS_RS_REV)"
  GST_PLUGINS_RS_COMMIT="$(target_suite_default GST_PLUGINS_RS_COMMIT)"
fi

: "${GST_PLUGINS_RS_REV:?GST_PLUGINS_RS_REV must be set}"
: "${GST_PLUGINS_RS_COMMIT:?GST_PLUGINS_RS_COMMIT must be set}"

repository="${GST_PLUGINS_RS_REPOSITORY:-https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs.git}"
checkout="${GPRS_DIR:-target/gst-plugins-rs}"

if [[ ! "$GST_PLUGINS_RS_REV" =~ ^[A-Za-z0-9._-]+$ ]]; then
  echo "ERROR: unsafe gst-plugins-rs revision: $GST_PLUGINS_RS_REV" >&2
  exit 1
fi
if [[ ! "$GST_PLUGINS_RS_COMMIT" =~ ^[0-9a-f]{40}$ ]]; then
  echo "ERROR: GST_PLUGINS_RS_COMMIT must be a full lowercase commit SHA" >&2
  exit 1
fi

mkdir -p "$(dirname "$checkout")"
verifier="$(mktemp -d "${checkout}.verify.XXXXXX")"
trap 'rm -rf "$verifier"' EXIT

git -C "$verifier" init -q
authority_ref="refs/ceralive/gst-plugins-rs-authority"
git -C "$verifier" fetch --quiet --no-tags --depth=1 "$repository" \
  "+refs/tags/${GST_PLUGINS_RS_REV}:${authority_ref}"
authoritative_commit="$(git -C "$verifier" rev-parse "${authority_ref}^{commit}")"

if [[ "$authoritative_commit" != "$GST_PLUGINS_RS_COMMIT" ]]; then
  echo "ERROR: upstream tag ${GST_PLUGINS_RS_REV} resolves to ${authoritative_commit}, expected ${GST_PLUGINS_RS_COMMIT}" >&2
  exit 1
fi

cached_commit=""
cached_status="invalid checkout"
if [[ -d "$checkout/.git" ]]; then
  cached_commit="$(git -C "$checkout" rev-parse HEAD 2>/dev/null || true)"
  cached_status="$(git -C "$checkout" status --porcelain=v1 \
    --untracked-files=all --ignored=matching 2>/dev/null || printf '%s' 'invalid checkout')"
fi
if [[ "$cached_commit" == "$authoritative_commit" && -z "$cached_status" ]]; then
  echo "gst-plugins-rs checkout verified at ${authoritative_commit}"
  exit 0
fi

git -C "$verifier" checkout --quiet --detach "$authoritative_commit"
if [[ -n "$(git -C "$verifier" status --porcelain=v1 --untracked-files=all --ignored=matching)" ]]; then
  echo "ERROR: authoritative gst-plugins-rs checkout is not clean" >&2
  exit 1
fi
rm -rf "$checkout"
mv "$verifier" "$checkout"
trap - EXIT
echo "gst-plugins-rs checkout refreshed at ${authoritative_commit}"
