#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin"

# Every privileged command goes through sudo, so this records them all and runs none.
# The first $SLOW_DOWNLOADS downloads hit their time limit.
cat >"$tmp/bin/sudo" <<'SH'
#!/usr/bin/env bash
if [[ "$1" == timeout ]]; then
  printf 'download:%s:%s\n' "$3" "${*: -2}" >>"$EVENTS"
  (($(grep -c '^download' "$EVENTS") > SLOW_DOWNLOADS)) || exit 124
else
  printf '%s\n' "$*" >>"$EVENTS"
fi
SH
chmod +x "$tmp/bin/sudo"
export PATH="$tmp/bin:$PATH"

run_case() (
  export SLOW_DOWNLOADS="$1" EVENTS="$tmp/$1.events"
  status=0
  bash "$root/ci/apt-install.sh" pkg-a pkg-b >"$tmp/$1.log" 2>&1 || status=$?
  observed="$status: $(paste -sd '|' "$EVENTS")"
  if [[ "$observed" != "$2" ]]; then
    printf '%s slow downloads: expected [%s], observed [%s]\n' "$1" "$2" "$observed" >&2
    exit 1
  fi
)

next_mirror='sed -i 1d /etc/apt/apt-mirrors.txt'
install='apt-get install -y --no-install-recommends -o Dpkg::Options::=--force-unsafe-io pkg-a pkg-b'
run_case 0 "0: download:40:pkg-a pkg-b|$install"
run_case 1 "0: download:40:pkg-a pkg-b|$next_mirror|download:600:pkg-a pkg-b|$install"
run_case 2 "124: download:40:pkg-a pkg-b|$next_mirror|download:600:pkg-a pkg-b"
echo 'apt install contract: PASS'
