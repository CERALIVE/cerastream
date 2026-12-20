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
grep -Fxq 'StateDirectory=cerastream' "${unit}"
grep -Fxq 'StateDirectoryMode=0750' "${unit}"
grep -Fxq 'Environment=HOME=/var/lib/cerastream' "${unit}"
grep -Fq 'packaging/mic-ucm/=/usr/share/cerastream/mic-ucm/' "${workflow}"
grep -Fq -- '--license "GPL-3.0-or-later"' "${workflow}"
grep -Fq 'packaging/copyright=/usr/share/doc/cerastream/copyright' "${workflow}"
grep -Fq "cp LICENSE NOTICE \"tarball/cerastream-\${VERSION}/\"" "${workflow}"
grep -Fq "packaging/copyright > \"tarball/cerastream-\${VERSION}/copyright\"" "${workflow}"
grep -q 'relay_protocol = "srtla"' "${config}"
grep -Fq -- '--depends "gstreamer1.0-libuvcsrc"' "${workflow}"
grep -Fq 'dpkg --ignore-depends=libsrt1.5-ceralive,gstreamer1.0-libuvcsrc -i' \
  "${root}/tests/ci/deb-install-smoke.sh"
