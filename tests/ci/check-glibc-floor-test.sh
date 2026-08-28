#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
gate="${root}/ci/check-glibc-floor.sh"
fixture="${root}/tests/ci/fixtures/check-glibc-floor-over-ceiling.objdump"
compliant_fixture="${root}/tests/ci/fixtures/check-glibc-floor-compliant.objdump"

fail() {
  printf 'check-glibc-floor test: %s\n' "$1" >&2
  exit 1
}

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
grep -Fqx 'GLIBC_2.39: future_symbol' <<<"${output}" || fail 'missing offending GLIBC version or symbol'

# Given: no ELF arguments.
# When: the gate is invoked.
# Then: it exits non-zero with usage.
if output=$("${gate}" 2>&1); then
  fail 'missing arguments passed'
fi
grep -Fq 'usage: check-glibc-floor.sh <elf> [<elf> ...]' <<<"${output}" || fail 'missing usage text'

echo 'check-glibc-floor test: PASS'
