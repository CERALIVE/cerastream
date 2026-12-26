#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
unit="${root}/packaging/systemd/cerastream.service"
postinst="${root}/packaging/postinst"
workflow="${root}/.github/workflows/publish-release.yml"
config="${root}/packaging/cerastream.toml.example"

grep -qx 'ExecStart=/usr/bin/cerastream run --config /etc/cerastream.toml' "${unit}"
# KillMode=mixed sweeps the whole cgroup and kills libuvc's reattach helper
# mid-repair, wedging the camera. See the unit's own comment and
# packaging/tests/killmode-helper-survival/.
grep -qx 'KillMode=process' "${unit}"
grep -q 'CERASTREAM_DEFAULT_CONFIG="/usr/share/cerastream/cerastream.toml.example"' "${postinst}"
grep -q "install -D -m 0644 \"\\\$CERASTREAM_DEFAULT_CONFIG\" \"\\\$CERASTREAM_TOML\"" "${postinst}"
grep -q 'packaging/cerastream.toml.example=/usr/share/cerastream/cerastream.toml.example' "${workflow}"
grep -Fxq 'Environment=ALSA_CONFIG_UCM2=/usr/share/cerastream/mic-ucm' "${unit}"
grep -Fq 'packaging/mic-ucm/=/usr/share/cerastream/mic-ucm/' "${workflow}"
grep -Fq -- '--license "GPL-3.0-or-later"' "${workflow}"
grep -Fq 'packaging/copyright=/usr/share/doc/cerastream/copyright' "${workflow}"
grep -Fq "cp LICENSE NOTICE \"tarball/cerastream-\${VERSION}/\"" "${workflow}"
grep -Fq "packaging/copyright > \"tarball/cerastream-\${VERSION}/copyright\"" "${workflow}"
grep -q 'relay_protocol = "srtla"' "${config}"
# With the camera plugin 2026.9.0, a start on a camera that answers nothing never
# returns, so the package refuses it. A test package of the plugin's main, a beta and
# the next release must still install.
read -r relation floor < <(sed -nE \
  's/^ *--depends "gstreamer1\.0-libuvcsrc \((.+)\)" \\$/\1/p' "${workflow}") || {
  echo 'the engine package names no camera plugin version' >&2
  exit 1
}
for refused in 2026.8.0 2026.9.0; do
  if dpkg --compare-versions "${refused}" "${relation}" "${floor}"; then
    echo "the engine package accepts the camera plugin ${refused}" >&2
    exit 1
  fi
done
for accepted in 2026.9.0+test14.85b27eef 2026.12.1-beta.1 2026.12.0; do
  if ! dpkg --compare-versions "${accepted}" "${relation}" "${floor}"; then
    echo "the engine package refuses the camera plugin ${accepted}" >&2
    exit 1
  fi
done
grep -Fq 'dpkg --ignore-depends=libsrt1.5-ceralive,gstreamer1.0-libuvcsrc -i' \
  "${root}/tests/ci/deb-install-smoke.sh"
