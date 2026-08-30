#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
gate="${root}/ci/check-glibc-floor.sh"
compliant_fixture="${root}/tests/ci/fixtures/check-glibc-floor-compliant.objdump"
# shellcheck source=ci/cross/target-suite-lib.sh
source "${root}/ci/cross/target-suite-lib.sh"

fail() {
  printf 'check-glibc-floor test: %s\n' "$1" >&2
  exit 1
}

# The over-ceiling negative control is DERIVED from the declared floor rather than
# committed as a literal. A hardcoded version silently stops being over the ceiling
# the first time the suite flips past it — GLIBC_2.39 was a valid control against
# bookworm's 2.36 and became a no-op against trixie's 2.41, turning the only proof
# that the gate rejects anything into a test that proves nothing.
floor="$(target_suite_declared GLIBC_FLOOR)"
over_ceiling_version="GLIBC_${floor%.*}.$((${floor##*.} + 1))"
fixture="$(mktemp)"
trap 'rm -f "${fixture}"' EXIT
printf '0000000000000000      DF *UND*  0000000000000000 (%s) future_symbol\n' \
  "${over_ceiling_version}" >"${fixture}"

# Given: a host ELF whose GLIBC imports are at or below the Bookworm floor.
# When: the gate inspects it with the real objdump.
# Then: it succeeds.
"${gate}" /bin/true /bin/true

# Given: a real compliant ELF plus a synthetic objdump output above the floor.
# When: the overridable objdump seam reads both arguments.
# Then: the whole invocation fails and identifies the version and symbol.
if output=$(env OBJDUMP=cat "${gate}" "${compliant_fixture}" "${fixture}" 2>&1); then
  fail 'synthetic over-ceiling import passed'
fi
grep -Fqx "${over_ceiling_version}: future_symbol" <<<"${output}" ||
  fail 'missing offending GLIBC version or symbol'

# Given: no ELF arguments.
# When: the gate is invoked.
# Then: it exits non-zero with usage.
if output=$("${gate}" 2>&1); then
  fail 'missing arguments passed'
fi
grep -Fq 'usage: check-glibc-floor.sh <elf> [<elf> ...]' <<<"${output}" || fail 'missing usage text'

echo 'check-glibc-floor test: PASS'
