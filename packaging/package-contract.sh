#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
unit="${root}/packaging/systemd/cerastream.service"
postinst="${root}/packaging/postinst"
workflow="${root}/.github/workflows/publish-release.yml"
config="${root}/packaging/cerastream.toml.example"

grep -qx 'ExecStart=/usr/bin/cerastream run --config /etc/cerastream.toml' "${unit}"
grep -q 'CERASTREAM_DEFAULT_CONFIG="/usr/share/cerastream/cerastream.toml.example"' "${postinst}"
grep -q "install -D -m 0644 \"\\\$CERASTREAM_DEFAULT_CONFIG\" \"\\\$CERASTREAM_TOML\"" "${postinst}"
grep -q 'packaging/cerastream.toml.example=/usr/share/cerastream/cerastream.toml.example' "${workflow}"
grep -q 'relay_protocol = "srtla"' "${config}"
