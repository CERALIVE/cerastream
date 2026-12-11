#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin"

cat >"$tmp/bin/git" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == -C ]]; then
  printf '%s\n' "$FIXTURE_COMMIT"
  exit 0
fi
[[ "$1" == clone ]]
printf 'clone\n' >>"$EVENTS"
if [[ "$FETCH_CASE" == missing-tag ]]; then
  echo 'fatal: Remote branch not found in upstream origin' >&2
  exit 128
fi
if [[ "$FETCH_CASE" == persistent || ! -e "$REPLIED" ]]; then
  touch "$REPLIED"
  if [[ "$FETCH_CASE" == packfile ]]; then
    echo "error: RPC failed; HTTP $HTTP_STATUS curl 22 The requested URL returned error: $HTTP_STATUS" >&2
    echo "fatal: expected 'packfile'" >&2
  else
    echo "fatal: unable to access 'https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs.git/': The requested URL returned error: $HTTP_STATUS" >&2
  fi
  exit 128
fi
SH

cat >"$tmp/record" <<'SH'
#!/usr/bin/env bash
command="${0##*/}"
if [[ "$command" == sleep ]]; then
  command="sleep:$1"
fi
printf '%s\n' "$command" >>"$EVENTS"
SH
chmod +x "$tmp/bin/git" "$tmp/record"
for command in cargo gst-inspect-1.0 sleep; do
  ln -s "$tmp/record" "$tmp/bin/$command"
done

export PATH="$tmp/bin:$PATH" GST_PLUGINS_RS_REV=gstreamer-test
export GST_PLUGINS_RS_COMMIT=07ea11aaa3bdca8c983cc2bfb7573a83da3b0f5b
export GST_PLUGINS_RS_SRC_DIR="$tmp/source" GST_PLUGINS_RS_TARGET_DIR="$tmp/target"

run_case() (
  export FETCH_CASE="$1" FIXTURE_COMMIT="$2" HTTP_STATUS="${4:-500}"
  export EVENTS="$tmp/$FETCH_CASE.events" REPLIED="$tmp/$FETCH_CASE.replied"
  export GITHUB_ENV="$tmp/$FETCH_CASE.env"
  status=0
  bash "$root/ci/build-fallbackswitch.sh" >"$tmp/$FETCH_CASE.log" 2>&1 || status=$?
  observed="$status: $(paste -sd ' ' "$EVENTS")"
  if [[ "$observed" != "$3" ]]; then
    printf '%s: expected [%s], observed [%s]\n' "$FETCH_CASE" "$3" "$observed" >&2
    cat "$tmp/$FETCH_CASE.log" >&2
    exit 1
  fi
  if [[ "$status" == 0 ]]; then
    test "$(<"$GITHUB_ENV")" = "GST_PLUGIN_PATH=$GST_PLUGINS_RS_TARGET_DIR/release"
  else
    test ! -e "$GITHUB_ENV"
  fi
)

run_case unavailable "$GST_PLUGINS_RS_COMMIT" '0: clone sleep:2 clone cargo gst-inspect-1.0'
run_case packfile "$GST_PLUGINS_RS_COMMIT" '0: clone sleep:2 clone cargo gst-inspect-1.0'
run_case persistent "$GST_PLUGINS_RS_COMMIT" '128: clone sleep:2 clone sleep:4 clone'
run_case missing-tag "$GST_PLUGINS_RS_COMMIT" '128: clone'
run_case moved-tag 0000000000000000000000000000000000000000 '1: clone sleep:2 clone'
for status in 502 503 504; do
  run_case "unavailable-$status" "$GST_PLUGINS_RS_COMMIT" '0: clone sleep:2 clone cargo gst-inspect-1.0' "$status"
done
# 501 and client errors are not transient: they fail on the first attempt.
for status in 501 429 404 403; do
  run_case "http-$status" "$GST_PLUGINS_RS_COMMIT" '128: clone' "$status"
done
echo 'fallbackswitch fetch contract: PASS'
