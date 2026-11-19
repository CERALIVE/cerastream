#!/usr/bin/env python3
"""Per-file pure-LOC gate + legacy-debt register for cerastream (Todo 6).

Two numbers per Rust file:

  * PHYSICAL LOC — every line (== `wc -l`).
  * PURE LOC     — production lines only: physical minus every line inside a
                   `#[cfg(test)]` block, minus whole files under a `tests/`
                   directory, minus generated files.

Gate (PURE LOC): WARN > 750, FAIL > 1000. A file at exactly 1000 pure LOC PASSES.
The FAIL gate is enforced ONLY for files added/modified in the PR diff
(`git diff --name-only <base>...`), so a legacy violator a PR does not touch
never fails that PR.

`legacy-loc-debt.txt` records the current violators, each with
`ceiling=<measured pure LOC at registration>`. A registered file may shrink but
NEVER grow past its ceiling. Ceilings are MONOTONIC: a ceiling may be lowered
(when a file shrinks) but a CI check rejects any attempt to RAISE one versus
git history. A file leaves the register (default <=1000 applies) once its pure
LOC is <=1000.

This module is the gate. There is intentionally no `clippy::file_length` lint —
it does not exist. `too_many_lines` / `cognitive_complexity` complement this from
the workspace lint table but do not replace per-file pure-LOC accounting.

Subcommands:
  count [--all|PATHS...]   report physical + pure LOC per file
  gate  [--base REF]       PR gate: threshold + register + journal policy
  check-register [--base]  monotonicity check only (ceiling never raised)
  unwrap-audit             reject production `.unwrap()` calls

Stdlib only (no third-party deps): runs anywhere Python 3.8+ is present.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

from rust_source import test_line_numbers as test_line_numbers
from rust_source_audits import (
    is_excluded_path as is_excluded_path,
    is_generated as is_generated,
    iter_rust_files,
    journal_violations,
    unaudited_unwrap_lines as unaudited_unwrap_lines,
    unwrap_violations,
)

WARN_THRESHOLD = 750
FAIL_THRESHOLD = 1000

REGISTER_FILE = "legacy-loc-debt.txt"
DEFAULT_BASE = "origin/main"

# A file >500 physical LOC is a debt CANDIDATE (coarse net); it earns a register
# row only if its measured PURE LOC exceeds the default FAIL gate.
DEBT_CANDIDATE_PHYSICAL = 500


def physical_loc(text: str) -> int:
    return text.count("\n")


def pure_loc(text: str) -> int:
    phys = physical_loc(text)
    excluded = {ln for ln in test_line_numbers(text) if 1 <= ln <= phys}
    return phys - len(excluded)


# --------------------------------------------------------------------------- #
# Path / generated exclusion                                                    #
# --------------------------------------------------------------------------- #
@dataclass(frozen=True)
class Measurement:
    path: str
    physical: int
    pure: int
    excluded: bool  # test-path or generated -> not subject to the pure-LOC gate


def measure_file(path: str) -> Measurement:
    with open(path, encoding="utf-8") as fh:
        text = fh.read()
    phys = physical_loc(text)
    if is_excluded_path(path) or is_generated(text):
        return Measurement(path, phys, 0, True)
    return Measurement(path, phys, pure_loc(text), False)


def classify_pure(pure: int) -> str:
    if pure > FAIL_THRESHOLD:
        return "fail"
    if pure > WARN_THRESHOLD:
        return "warn"
    return "ok"


# --------------------------------------------------------------------------- #
# Register (legacy-loc-debt.txt)                                                #
# --------------------------------------------------------------------------- #
@dataclass(frozen=True)
class RegRow:
    path: str
    physical: int
    pure: int
    ceiling: int


def parse_register(text: str) -> dict[str, RegRow]:
    rows: dict[str, RegRow] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        fields = line.split()
        path = fields[0]
        kv = {}
        for f in fields[1:]:
            if "=" in f:
                k, v = f.split("=", 1)
                kv[k] = v
        rows[path] = RegRow(
            path=path,
            physical=int(kv.get("physical", 0)),
            pure=int(kv.get("pure", 0)),
            ceiling=int(kv["ceiling"]),
        )
    return rows


def load_register(root: str) -> dict[str, RegRow]:
    path = os.path.join(root, REGISTER_FILE)
    if not os.path.exists(path):
        return {}
    with open(path, encoding="utf-8") as fh:
        return parse_register(fh.read())


def _git(root: str, *args: str) -> str | None:
    try:
        out = subprocess.run(
            ["git", *args],
            cwd=root,
            check=True,
            capture_output=True,
            text=True,
        )
        return out.stdout
    except subprocess.CalledProcessError:
        return None


def load_register_at(root: str, ref: str) -> dict[str, RegRow]:
    out = _git(root, "show", f"{ref}:{REGISTER_FILE}")
    if out is None:
        return {}  # register did not exist at base (first introduction)
    return parse_register(out)


def check_monotonic(root: str, base: str) -> list[str]:
    """Return a list of violation messages: any ceiling RAISED vs `base`."""
    old = load_register_at(root, base)
    new = load_register(root)
    problems = []
    for path, new_row in new.items():
        old_row = old.get(path)
        if old_row is not None and new_row.ceiling > old_row.ceiling:
            problems.append(
                f"{path}: ceiling RAISED {old_row.ceiling} -> {new_row.ceiling} "
                f"(monotonicity violation: a ceiling may only be lowered)"
            )
    return problems


# --------------------------------------------------------------------------- #
# Repo scan                                                                     #
# --------------------------------------------------------------------------- #
def repo_root() -> str:
    out = _git(os.getcwd(), "rev-parse", "--show-toplevel")
    return out.strip() if out else os.getcwd()


def touched_rust_files(root: str, base: str) -> list[str]:
    out = _git(root, "diff", "--name-only", f"{base}...")
    if out is None:  # base ref unavailable (local branch w/o remote) — fall back
        out = _git(root, "diff", "--name-only", base) or ""
    files = []
    for line in out.splitlines():
        line = line.strip()
        if line.endswith(".rs") and os.path.exists(os.path.join(root, line)):
            files.append(line)
    return files


# --------------------------------------------------------------------------- #
# Subcommands                                                                   #
# --------------------------------------------------------------------------- #
def cmd_count(args: argparse.Namespace) -> int:
    root = repo_root()
    if args.all or not args.paths:
        paths = iter_rust_files(root)
    else:
        paths = args.paths
    rows = []
    for p in paths:
        full = p if os.path.isabs(p) else os.path.join(root, p)
        m = measure_file(full)
        rows.append((p, m))
    rows.sort(key=lambda r: r[1].physical, reverse=True)
    print(f"{'PHYSICAL':>9} {'PURE':>7}  FILE")
    for p, m in rows:
        tag = " (excluded: test-path/generated)" if m.excluded else ""
        if not args.all or m.physical >= DEBT_CANDIDATE_PHYSICAL:
            print(f"{m.physical:>9} {m.pure:>7}  {p}{tag}")
    return 0


def cmd_unwrap_audit(_args: argparse.Namespace) -> int:
    violations = unwrap_violations(repo_root())
    if violations:
        print("unwrap audit FAILED:", file=sys.stderr)
        for violation in violations:
            print(f"  {violation}", file=sys.stderr)
        return 1
    print("unwrap audit PASSED: no production .unwrap() calls")
    return 0


def cmd_gate(args: argparse.Namespace) -> int:
    root = repo_root()
    base = args.base
    register = load_register(root)
    failures: list[str] = []
    warnings: list[str] = []

    # 1. Monotonicity: a register ceiling may never be raised vs base.
    for msg in check_monotonic(root, base):
        failures.append(f"[register] {msg}")

    # 2. Journal policy covers production sources even on pushes to main.
    failures.extend(f"[journal] {msg}" for msg in journal_violations(Path(root)))

    # 3. Per-file pure-LOC gate, touched files only.
    touched = touched_rust_files(root, base)
    if not touched:
        print(f"[gate] no touched .rs files vs {base} for pure-LOC checks")
    for rel in touched:
        full = os.path.join(root, rel)
        m = measure_file(full)
        if m.excluded:
            print(f"[gate] skip {rel} (test-path/generated, physical={m.physical})")
            continue
        row = register.get(rel)
        if row is not None:
            if m.pure > row.ceiling:
                failures.append(
                    f"[gate] {rel}: pure={m.pure} exceeds register ceiling={row.ceiling} "
                    f"(no-regrowth): a registered file may shrink but never grow"
                )
            else:
                print(f"[gate] ok  {rel}: pure={m.pure} <= ceiling={row.ceiling} (registered)")
            continue
        verdict = classify_pure(m.pure)
        if verdict == "fail":
            failures.append(
                f"[gate] {rel}: pure={m.pure} > FAIL threshold {FAIL_THRESHOLD} "
                f"(not registered)"
            )
        elif verdict == "warn":
            warnings.append(f"[gate] {rel}: pure={m.pure} > WARN threshold {WARN_THRESHOLD}")
        else:
            print(f"[gate] ok  {rel}: pure={m.pure}")

    for w in warnings:
        print(f"WARN  {w}")
    for f in failures:
        print(f"FAIL  {f}")
    if failures:
        print(f"\n[gate] FAILED: {len(failures)} violation(s), {len(warnings)} warning(s)")
        return 1
    print(f"\n[gate] PASSED ({len(warnings)} warning(s))")
    return 0


def cmd_check_register(args: argparse.Namespace) -> int:
    root = repo_root()
    problems = check_monotonic(root, args.base)
    if problems:
        for p in problems:
            print(f"FAIL  [register] {p}")
        print(f"\n[register] FAILED: {len(problems)} monotonicity violation(s)")
        return 1
    print("[register] OK: no ceiling raised vs base")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="cerastream pure-LOC gate")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_count = sub.add_parser("count", help="report physical + pure LOC per file")
    p_count.add_argument("paths", nargs="*", help="files to measure (default: repo scan)")
    p_count.add_argument("--all", action="store_true", help="scan crates/ repo-wide")
    p_count.set_defaults(func=cmd_count)

    p_gate = sub.add_parser("gate", help="PR gate (pure LOC + register + journal policy)")
    p_gate.add_argument("--base", default=DEFAULT_BASE, help=f"base ref (default {DEFAULT_BASE})")
    p_gate.set_defaults(func=cmd_gate)

    p_reg = sub.add_parser("check-register", help="monotonicity check only")
    p_reg.add_argument("--base", default=DEFAULT_BASE)
    p_reg.set_defaults(func=cmd_check_register)

    p_unwrap = sub.add_parser("unwrap-audit", help="reject production .unwrap() calls")
    p_unwrap.set_defaults(func=cmd_unwrap_audit)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
