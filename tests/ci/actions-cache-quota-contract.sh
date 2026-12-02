#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
enforce="$root/ci/enforce-actions-cache-quota.sh"
fake_gh="$root/tests/ci/fake-gh-cache.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
trap 'printf "line %s failed: %s\n%s\n" "$LINENO" "$BASH_COMMAND" "${output:-}" >&2' ERR

inventory="$tmp/inventory.json"
deletions="$tmp/deletions"
printf '%s\n' '[
  {"id": 101, "sizeInBytes": 4000000000, "lastAccessedAt": "2026-07-01T00:00:00Z", "key": "oldest"},
  {"id": 102, "sizeInBytes": 3000000000, "lastAccessedAt": "2026-07-02T00:00:00Z", "key": "middle"},
  {"id": 103, "sizeInBytes": 2000000000, "lastAccessedAt": "2026-07-03T00:00:00Z", "key": "newest"}
]' >"$inventory"
: >"$deletions"

FAKE_GH_CACHE_INVENTORY="$inventory" \
FAKE_GH_CACHE_DELETE_LOG="$deletions" \
GH_BIN="$fake_gh" \
GITHUB_REPOSITORY="CERALIVE/cerastream" \
CERASTREAM_CACHE_RETAIN_BYTES=5000000000 \
CERASTREAM_CACHE_MAX_INCOMING_BYTES=2000000000 \
CERASTREAM_CACHE_QUOTA_BYTES=10000000000 bash "$enforce"

test "$(jq '[.[].sizeInBytes] | add // 0' "$inventory")" -le 5000000000
test "$(<"$deletions")" = "101"

if FAKE_GH_CACHE_INVENTORY="$inventory" \
  FAKE_GH_CACHE_DELETE_LOG="$deletions" \
  GH_BIN="$fake_gh" \
  GITHUB_REPOSITORY="CERALIVE/cerastream" \
  CERASTREAM_CACHE_RETAIN_BYTES=9000000000 \
  CERASTREAM_CACHE_MAX_INCOMING_BYTES=2000000000 \
  CERASTREAM_CACHE_QUOTA_BYTES=10000000000 bash "$enforce" >/dev/null 2>&1; then
  echo "expected unsafe retained plus incoming budget to fail" >&2
  exit 1
fi

# GitHub's cache list lags behind deletions, so the check after an eviction re-reads it a
# bounded number of times. Each case starts from three caches above the retained budget.
mkdir "$tmp/bin"
cat >"$tmp/bin/sleep" <<'SLEEP'
#!/usr/bin/env bash
printf '%s\n' "$1" >>"$FAKE_SLEEP_LOG"
SLEEP
chmod +x "$tmp/bin/sleep"

start_case() {
  case_inventory="$tmp/$1.json"
  case_deletions="$tmp/$1.deletions"
  printf '%s\n' '[
    {"id": 201, "sizeInBytes": 4000, "lastAccessedAt": "2026-07-01T00:00:00Z", "key": "oldest"},
    {"id": 202, "sizeInBytes": 3000, "lastAccessedAt": "2026-07-02T00:00:00Z", "key": "middle"},
    {"id": 203, "sizeInBytes": 2000, "lastAccessedAt": "2026-07-03T00:00:00Z", "key": "newest"}
  ]' >"$case_inventory"
  : >"$case_deletions"
  case_sleeps="$tmp/$1.sleeps"
  : >"$case_sleeps"
}

# Four attempts without a delay, unless a case passes its own bound.
export CERASTREAM_CACHE_VERIFY_ATTEMPTS=4 CERASTREAM_CACHE_VERIFY_DELAY_SECONDS=0

run_case() {
  env PATH="$tmp/bin:$PATH" \
    FAKE_SLEEP_LOG="$case_sleeps" \
    FAKE_GH_CACHE_INVENTORY="$case_inventory" \
    FAKE_GH_CACHE_DELETE_LOG="$case_deletions" \
    GH_BIN="$fake_gh" \
    GITHUB_REPOSITORY="CERALIVE/cerastream" \
    CERASTREAM_CACHE_RETAIN_BYTES=5000 \
    CERASTREAM_CACHE_MAX_INCOMING_BYTES=2000 \
    CERASTREAM_CACHE_QUOTA_BYTES=10000 \
    "$@" bash "$enforce" 2>&1
}

expect_output() {
  if [[ "$2" != "$3" ]]; then
    printf '%s: unexpected output\n--- expected\n%s\n--- actual\n%s\n' "$1" "$2" "$3" >&2
    exit 1
  fi
}

evicted_lines='Actions cache inventory: 3 entries, 9000 bytes
evicted cache 201 (4000 bytes); planned total 5000'

start_case lagging
output="$(run_case FAKE_GH_CACHE_STALE_READS=3)" || {
  printf 'a lagging cache list must not fail the check:\n%s\n' "$output" >&2
  exit 1
}
expect_output lagging "$evicted_lines
Actions cache verification 1/4: 9000 bytes
Actions cache verification 2/4: 9000 bytes
Actions cache verification 3/4: 9000 bytes
Actions cache verification 4/4: 5000 bytes
Actions cache quota enforced: 5000 retained + 2000 incoming <= 10000 bytes" "$output"
test "$(<"$case_deletions")" = "201"

start_case consistent
output="$(run_case)"
expect_output consistent "$evicted_lines
Actions cache verification 1/4: 5000 bytes
Actions cache quota enforced: 5000 retained + 2000 incoming <= 10000 bytes" "$output"
test ! -s "$case_sleeps"

start_case never-converging
if output="$(run_case FAKE_GH_CACHE_STALE_READS=1000 CERASTREAM_CACHE_VERIFY_DELAY_SECONDS=7)"; then
  echo "expected an inventory that stays above the retained budget to fail" >&2
  exit 1
fi
expect_output never-converging "$evicted_lines
Actions cache verification 1/4: 9000 bytes
Actions cache verification 2/4: 9000 bytes
Actions cache verification 3/4: 9000 bytes
Actions cache verification 4/4: 9000 bytes
ERROR: Actions cache inventory remains 9000 bytes after eviction" "$output"
test "$(<"$case_deletions")" = "201"
test "$(paste -sd' ' "$case_sleeps")" = "7 7 7"

start_case defaults
if output="$(unset CERASTREAM_CACHE_VERIFY_ATTEMPTS CERASTREAM_CACHE_VERIFY_DELAY_SECONDS
  run_case FAKE_GH_CACHE_STALE_READS=1000)"; then
  echo "expected the default bound to fail" >&2
  exit 1
fi
test "$(grep -c '^Actions cache verification ./6: 9000 bytes$' <<<"$output")" -eq 6
test "$(paste -sd' ' "$case_sleeps")" = "10 10 10 10 10"

start_case no-eviction
output="$(run_case CERASTREAM_CACHE_RETAIN_BYTES=9000 CERASTREAM_CACHE_QUOTA_BYTES=12000)"
expect_output no-eviction "Actions cache inventory: 3 entries, 9000 bytes
Actions cache quota enforced: 9000 retained + 2000 incoming <= 12000 bytes" "$output"
test ! -s "$case_deletions"
test "$(grep -cx 'cache list' "$case_inventory.calls")" -eq 2

# With nothing evicted there is nothing to wait for: one check, failing as before.
start_case grown-without-eviction
later="$(jq '. + [{"id": 204, "sizeInBytes": 1000, "lastAccessedAt": "2026-07-04T00:00:00Z", "key": "new"}]' \
  "$case_inventory")"
if output="$(run_case CERASTREAM_CACHE_RETAIN_BYTES=9000 CERASTREAM_CACHE_QUOTA_BYTES=12000 \
  FAKE_GH_CACHE_LATER_REPLY="$later")"; then
  echo "expected an inventory above the retained budget to fail" >&2
  exit 1
fi
expect_output grown-without-eviction "Actions cache inventory: 3 entries, 9000 bytes
ERROR: Actions cache inventory remains 10000 bytes after eviction" "$output"
test "$(grep -cx 'cache list' "$case_inventory.calls")" -eq 2

# The defaults above are the upper bounds; this is the lower one.
start_case lower-bounds
if output="$(run_case CERASTREAM_CACHE_VERIFY_ATTEMPTS=1 CERASTREAM_CACHE_VERIFY_DELAY_SECONDS=0 \
  FAKE_GH_CACHE_STALE_READS=1000)"; then
  echo "expected a single stale verification read to fail" >&2
  exit 1
fi
expect_output lower-bounds "$evicted_lines
Actions cache verification 1/1: 9000 bytes
ERROR: Actions cache inventory remains 9000 bytes after eviction" "$output"
test ! -s "$case_sleeps"

# Any other setting is refused before the first gh call, so nothing is read or deleted. The
# three long counts overflow Bash arithmetic: to a negative number, to 0 and to 1. A regex
# range like [1-6] also matches other digit characters in a locale such as en_US.UTF-8.
locales="$(locale -a 2>/dev/null || true)"
digit_locale=C
if grep -qix 'en_US\.utf-\?8' <<<"$locales"; then
  digit_locale=en_US.UTF-8
fi
invalid=0
for name in VERIFY_ATTEMPTS VERIFY_DELAY_SECONDS RETAIN_BYTES MAX_INCOMING_BYTES QUOTA_BYTES; do
  error="ERROR: CERASTREAM_CACHE_VERIFY_ATTEMPTS must be 1-6 and CERASTREAM_CACHE_VERIFY_DELAY_SECONDS 0-10"
  case "$name" in
    VERIFY_ATTEMPTS) values=(0 7 10 30) ;;
    VERIFY_DELAY_SECONDS) values=(11 99 600) ;;
    *)
      values=(1000000000000000)
      error="ERROR: cache budgets must be non-negative integers of at most 15 digits"
      ;;
  esac
  for value in "${values[@]}" 9223372036854775808 18446744073709551616 18446744073709551617 \
    -1 +5 05 00 1.5 5s many ' ' ' 5' '5 ' $'5\n' '5 6' 0x5 '1+1' \
    '²' '٥' '５'; do
    invalid=$((invalid + 1))
    start_case "invalid-$invalid"
    if output="$(run_case LC_ALL="$digit_locale" "CERASTREAM_CACHE_$name=$value")"; then
      echo "expected CERASTREAM_CACHE_$name='$value' to be rejected" >&2
      exit 1
    fi
    expect_output "CERASTREAM_CACHE_$name='$value'" "$error" "$output"
    test ! -e "$case_inventory.calls"
    test ! -s "$case_deletions"
  done
done

# An empty list is a valid inventory of zero bytes; a reply without usable sizes is not.
start_case empty-list
output="$(run_case FAKE_GH_CACHE_FIRST_REPLY='[]' FAKE_GH_CACHE_LATER_REPLY='[]')"
expect_output empty-list "Actions cache inventory: 0 entries, 0 bytes
Actions cache quota enforced: 0 retained + 2000 incoming <= 10000 bytes" "$output"

start_case empty-poll
output="$(run_case FAKE_GH_CACHE_LATER_REPLY='[]')"
expect_output empty-poll "$evicted_lines
Actions cache verification 1/4: 0 bytes
Actions cache quota enforced: 0 retained + 2000 incoming <= 10000 bytes" "$output"

start_case zero-size
output="$(run_case FAKE_GH_CACHE_LATER_REPLY='[{"id": 1, "sizeInBytes": 0}]')"
grep -qx 'Actions cache verification 1/4: 0 bytes' <<<"$output"

unreadable='ERROR: Actions cache inventory is not a JSON array of caches with an id and a size'
unread=0
for reply in '' ' ' 'null' 'false' '5' '"text"' '{}' '[] []' '[' 'not json' '[{}]' '[null]' '[5]' \
  '[{"id": 1}]' '[{"id": 1, "sizeInBytes": null}]' '[{"id": 1, "sizeInBytes": "4000"}]' \
  '[{"id": 1, "sizeInBytes": true}]' '[{"id": 1, "sizeInBytes": -1}]' \
  '[{"id": 1, "sizeInBytes": 1.5}]' '[{"id": 1, "sizeInBytes": 1e300}]' \
  '[{"id": 1, "sizeInBytes": 1000000000000000}]' '[{"id": 1, "sizeInBytes": 18446744073709551616}]' \
  '[{"id": 1, "sizeInBytes": 600000000000000}, {"id": 2, "sizeInBytes": 600000000000000}]' \
  '[{"id": 1, "sizeInBytes": 0}, {"id": 2}]' '[{"sizeInBytes": 0}]' '[{"id": "1", "sizeInBytes": 0}]'; do
  for position in first first-poll later-poll without-eviction; do
    unread=$((unread + 1))
    start_case "unreadable-$unread"
    case "$position" in
      first)
        settings=(FAKE_GH_CACHE_FIRST_REPLY="$reply")
        expected="$unreadable"
        ;;
      first-poll)
        settings=(FAKE_GH_CACHE_LATER_REPLY="$reply")
        expected="$evicted_lines"$'\n'"$unreadable"
        ;;
      later-poll)
        settings=(FAKE_GH_CACHE_LATER_REPLY="$reply" FAKE_GH_CACHE_STALE_READS=1)
        expected="$evicted_lines"$'\nActions cache verification 1/4: 9000 bytes\n'"$unreadable"
        ;;
      without-eviction)
        settings=(FAKE_GH_CACHE_LATER_REPLY="$reply" CERASTREAM_CACHE_RETAIN_BYTES=9000
          CERASTREAM_CACHE_QUOTA_BYTES=12000)
        expected=$'Actions cache inventory: 3 entries, 9000 bytes\n'"$unreadable"
        ;;
    esac
    if output="$(run_case "${settings[@]}")"; then
      printf "expected the reply '%s' (%s) to be rejected:\n%s\n" "$reply" "$position" "$output" >&2
      exit 1
    fi
    # jq explains a reply it cannot parse on lines of its own.
    expect_output "reply '$reply' ($position)" "$expected" "$(grep -vE '^(jq: |parse error: )' <<<"$output")"
    if [[ "$position" == first ]]; then
      test ! -s "$case_deletions"
    fi
  done
done

# A failing gh or jq is a failure even when it printed a total that would pass.
for stale_reads in 0 1; do
  start_case "gh-failure-$stale_reads"
  status=0
  output="$(run_case FAKE_GH_CACHE_LATER_REPLY='[]' FAKE_GH_CACHE_LATER_STATUS=7 \
    FAKE_GH_CACHE_STALE_READS="$stale_reads")" || status=$?
  test "$status" -eq 7
  test "$(grep -cx 'cache list' "$case_inventory.calls")" -eq $((2 + stale_reads))
done

mkdir "$tmp/jq-bin"
cat >"$tmp/jq-bin/jq" <<'JQ'
#!/usr/bin/env bash
if [[ -s "$FAKE_GH_CACHE_DELETE_LOG" ]]; then
  echo 0
  exit 9
fi
exec "$REAL_JQ" "$@"
JQ
chmod +x "$tmp/jq-bin/jq"
start_case jq-failure
if output="$(run_case PATH="$tmp/jq-bin:$tmp/bin:$PATH" REAL_JQ="$(command -v jq)" \
  FAKE_GH_CACHE_LATER_REPLY='[]')"; then
  printf 'expected a failing jq to fail the check:\n%s\n' "$output" >&2
  exit 1
fi
expect_output jq-failure "$evicted_lines"$'\n'"$unreadable" "$output"

echo "actions cache quota contract: PASS"
