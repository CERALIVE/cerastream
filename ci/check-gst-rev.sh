#!/usr/bin/env bash
set -euo pipefail
# Asserts that GST_PLUGINS_RS_REV is identical in ci.yml and publish-release.yml.
# Both files are in-repo (Rule D safe: no path escapes the checkout root). The
# fallbackswitch .so the live graph needs is built from this gst-plugins-rs rev in
# BOTH workflows, so a silent drift between them would ship an ABI-mismatched plugin.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

CI_REV=$(grep 'GST_PLUGINS_RS_REV:' "$REPO_ROOT/.github/workflows/ci.yml" | head -1 | awk '{print $2}')
PUB_REV=$(grep 'GST_PLUGINS_RS_REV:' "$REPO_ROOT/.github/workflows/publish-release.yml" | head -1 | awk '{print $2}')

if [ -z "$CI_REV" ] || [ -z "$PUB_REV" ]; then
  echo "ERROR: could not read GST_PLUGINS_RS_REV from one or both workflows"
  echo "  ci.yml:              ${CI_REV:-<empty>}"
  echo "  publish-release.yml: ${PUB_REV:-<empty>}"
  exit 1
fi

if [ "$CI_REV" != "$PUB_REV" ]; then
  echo "ERROR: GST_PLUGINS_RS_REV mismatch!"
  echo "  ci.yml:              $CI_REV"
  echo "  publish-release.yml: $PUB_REV"
  exit 1
fi
echo "OK: GST_PLUGINS_RS_REV=$CI_REV (consistent across ci.yml + publish-release.yml)"
