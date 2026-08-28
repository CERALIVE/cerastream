#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=ci/cross/target-suite.env
source "${here}/cross/target-suite.env"

if (($# == 0)); then
  echo "usage: check-glibc-floor.sh <elf> [<elf> ...]" >&2
  exit 2
fi

if [[ -n "${OBJDUMP:-}" ]]; then
  dump_tool="${OBJDUMP}"
  dump_mode="objdump"
elif command -v objdump >/dev/null 2>&1; then
  dump_tool="objdump"
  dump_mode="objdump"
elif command -v readelf >/dev/null 2>&1; then
  dump_tool="readelf"
  dump_mode="readelf"
else
  echo "ERROR: neither objdump nor readelf is available" >&2
  exit 1
fi

status=0
for elf in "$@"; do
  if [[ "${dump_mode}" == "objdump" ]]; then
    if ! symbols="$("${dump_tool}" -T "${elf}")"; then
      echo "ERROR: failed to inspect ${elf} with ${dump_tool} -T" >&2
      exit 1
    fi
  elif ! symbols="$("${dump_tool}" -V "${elf}")"; then
    echo "ERROR: failed to inspect ${elf} with ${dump_tool} -V" >&2
    exit 1
  fi

  versions="$(printf '%s\n' "${symbols}" | grep -o 'GLIBC_[0-9.]*' | sort -Vu || true)"
  if [[ -z "${versions}" ]]; then
    echo "ERROR: ${elf} has no GLIBC version references" >&2
    status=1
    continue
  fi

  required_glibc="$(tail -n 1 <<<"${versions}")"
  echo "${elf} requires at most ${required_glibc}; device ceiling is GLIBC_${GLIBC_FLOOR}"

  while IFS= read -r required_glibc; do
    [[ -z "${required_glibc}" ]] && continue
    if dpkg --compare-versions "${required_glibc#GLIBC_}" gt "${GLIBC_FLOOR}"; then
      echo "ERROR: ${elf} imports ${required_glibc}, which exceeds GLIBC_${GLIBC_FLOOR}" >&2
      if [[ "${dump_mode}" == "objdump" ]]; then
        offending_symbols="$(printf '%s\n' "${symbols}" | awk -v version="${required_glibc}" '$0 ~ "\\(" version "\\)" { print $NF }' | sort -u)"
      else
        offending_symbols="$("${dump_tool}" -Ws --wide "${elf}" | awk -v version="${required_glibc}" 'index($0, "@" version) { name = $NF; sub(/@.*/, "", name); print name }' | sort -u)"
      fi
      if [[ -z "${offending_symbols}" ]]; then
        offending_symbols='<symbol unavailable>'
      fi
      while IFS= read -r symbol; do
        printf '%s: %s\n' "${required_glibc}" "${symbol}" >&2
      done <<<"${offending_symbols}"
      status=1
    fi
  done <<<"${versions}"
done

exit "${status}"
