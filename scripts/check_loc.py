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
  gate  [--base REF]       PR gate: threshold + register + monotonicity
  check-register [--base]  monotonicity check only (ceiling never raised)
  unwrap-audit             reject production `.unwrap()` calls

Stdlib only (no third-party deps): runs anywhere Python 3.8+ is present.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
from dataclasses import dataclass

WARN_THRESHOLD = 750
FAIL_THRESHOLD = 1000

REGISTER_FILE = "legacy-loc-debt.txt"
DEFAULT_BASE = "origin/main"

# A file >500 physical LOC is a debt CANDIDATE (coarse net); it earns a register
# row only if its measured PURE LOC exceeds the default FAIL gate.
DEBT_CANDIDATE_PHYSICAL = 500


# --------------------------------------------------------------------------- #
# Lexer: yield only "code" characters (outside comments / strings / char       #
# literals), each tagged with its 1-based source line. Everything a naive scan  #
# could mistake for test code — `#[cfg(test)]` text, braces, semicolons — that  #
# lives inside a comment or string therefore never reaches the classifier.      #
# --------------------------------------------------------------------------- #
def _code_chars(text: str) -> tuple[str, list[int]]:
    chars: list[str] = []
    lines: list[int] = []
    i = 0
    n = len(text)
    line = 1
    while i < n:
        c = text[i]
        if c == "\n":
            line += 1
            i += 1
            continue
        # line comment
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            i += 2
            while i < n and text[i] != "\n":
                i += 1
            continue
        # block comment (Rust block comments NEST)
        if c == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i] == "\n":
                    line += 1
                    i += 1
                elif text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # string forms (raw / byte / plain)
        adv = _try_string(text, i)
        if adv is not None:
            new_i, line_inc = adv
            line += line_inc
            i = new_i
            continue
        # char literal ('{', '\n', ...) vs lifetime ('a)
        if c == "'":
            new_i = _try_char(text, i)
            if new_i is not None:
                i = new_i
                continue
            # a lifetime/label — emit the quote as harmless code and move on
            chars.append(c)
            lines.append(line)
            i += 1
            continue
        chars.append(c)
        lines.append(line)
        i += 1
    return "".join(chars), lines


def _try_string(text: str, i: int) -> tuple[int, int] | None:
    """Skip a string starting at i. Returns (new_index, lines_consumed) or None."""
    n = len(text)
    j = i
    # optional byte-string prefix
    if text[j] == "b":
        if j + 1 < n and text[j + 1] in ('"', "r"):
            j += 1
        else:
            return None
    # raw string: r"..." / r#"..."# / r##"..."## (already past optional b)
    if j < n and text[j] == "r" and j + 1 < n and text[j + 1] in ('"', "#"):
        j += 1
        hashes = 0
        while j < n and text[j] == "#":
            hashes += 1
            j += 1
        if j >= n or text[j] != '"':
            return None
        j += 1
        closing = '"' + "#" * hashes
        line_inc = 0
        while j < n:
            if text[j] == "\n":
                line_inc += 1
                j += 1
                continue
            if text[j] == '"' and text[j : j + 1 + hashes] == closing:
                return (j + 1 + hashes, line_inc)
            j += 1
        return (j, line_inc)  # unterminated — consume to EOF
    # plain (or byte) string
    if j < n and text[j] == '"':
        j += 1
        line_inc = 0
        while j < n:
            ch = text[j]
            if ch == "\\":
                if j + 1 < n and text[j + 1] == "\n":
                    line_inc += 1
                j += 2
                continue
            if ch == "\n":
                line_inc += 1
                j += 1
                continue
            if ch == '"':
                return (j + 1, line_inc)
            j += 1
        return (j, line_inc)
    return None


def _try_char(text: str, i: int) -> int | None:
    """Skip a char literal at i (text[i] == "'"). Returns new index or None (lifetime)."""
    n = len(text)
    if i + 1 < n and text[i + 1] == "\\":
        j = i + 2
        while j < n and text[j] not in ("'", "\n"):
            j += 1
        if j < n and text[j] == "'":
            return j + 1
        return None
    if i + 2 < n and text[i + 2] == "'" and text[i + 1] not in ("'", "\n"):
        return i + 3
    return None


# --------------------------------------------------------------------------- #
# Classifier: which 1-based source lines are #[cfg(test)] test code.            #
# --------------------------------------------------------------------------- #
def _matching_bracket(code: str, open_idx: int) -> int:
    depth = 0
    j = open_idx
    while j < len(code):
        if code[j] == "[":
            depth += 1
        elif code[j] == "]":
            depth -= 1
            if depth == 0:
                return j
        j += 1
    return -1


def _is_test_only_cfg(attr: str) -> bool:
    """True iff the attribute body compiles ONLY under `test`.

    `cfg(test)` / `cfg(all(test, ...))` -> True.
    `cfg(not(test))`, `cfg(any(test, ...))`, `cfg_attr(test, ...)`, `derive(..)` -> False.
    """
    s = attr.strip()
    m = re.match(r"cfg\s*\((.*)\)\s*$", s, re.S)  # cfg( ... ) — NOT cfg_attr(
    if not m:
        return False
    pred = m.group(1).replace(" ", "")
    if "not(test)" in pred:
        return False
    if pred == "test":
        return True
    if pred.startswith("all(") and re.search(r"(^|[(,])test([),])", pred):
        return True
    return False


def _item_extent(code: str, start: int) -> int:
    """End index (inclusive) of the item beginning at `start` (after an attribute).

    A block item (mod/fn/impl) ends at the `}` closing its outermost brace; a
    statement item (use/const/type) ends at its top-level `;`. `;` inside
    `()`/`[]` (e.g. `[u8; 4]`) does not terminate.
    """
    brace = bracket = paren = 0
    opened = False
    j = start
    n = len(code)
    while j < n:
        ch = code[j]
        if ch == "{":
            brace += 1
            opened = True
        elif ch == "}":
            brace -= 1
            if opened and brace == 0 and bracket == 0 and paren == 0:
                return j
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            if bracket > 0:
                bracket -= 1
        elif ch == "(":
            paren += 1
        elif ch == ")":
            if paren > 0:
                paren -= 1
        elif ch == ";":
            if not opened and brace == 0 and bracket == 0 and paren == 0:
                return j
        j += 1
    return n - 1


def test_line_numbers(text: str) -> set[int]:
    """Set of 1-based line numbers that are inside a #[cfg(test)] region."""
    code, line_of = _code_chars(text)
    excluded: set[int] = set()
    i = 0
    n = len(code)
    while i < n:
        if code[i] == "#" and i + 1 < n and code[i + 1] == "[":
            close = _matching_bracket(code, i + 1)
            if close == -1:
                break
            attr = code[i + 2 : close]
            if _is_test_only_cfg(attr):
                start_line = line_of[i]
                end_idx = _item_extent(code, close + 1)
                end_line = line_of[end_idx] if end_idx < len(line_of) else line_of[-1]
                for ln in range(start_line, end_line + 1):
                    excluded.add(ln)
                i = end_idx + 1  # whole item consumed (nested attrs already covered)
                continue
        i += 1
    return excluded


def physical_loc(text: str) -> int:
    return text.count("\n")


def pure_loc(text: str) -> int:
    phys = physical_loc(text)
    excluded = {ln for ln in test_line_numbers(text) if 1 <= ln <= phys}
    return phys - len(excluded)


# --------------------------------------------------------------------------- #
# Path / generated exclusion                                                    #
# --------------------------------------------------------------------------- #
def is_excluded_path(path: str) -> bool:
    parts = path.replace("\\", "/").split("/")
    return "tests" in parts[:-1]  # any DIRECTORY named tests (not a `tests.rs` module)


def is_generated(text: str) -> bool:
    header = "\n".join(text.splitlines()[:5]).lower()
    return any(m in header for m in ("@generated", "do not edit", "auto-generated"))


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


def iter_rust_files(root: str) -> list[str]:
    found = []
    for base in ("crates",):
        for dirpath, _dirs, files in os.walk(os.path.join(root, base)):
            if "target" in dirpath.split(os.sep):
                continue
            for f in files:
                if f.endswith(".rs"):
                    found.append(os.path.relpath(os.path.join(dirpath, f), root))
    return sorted(found)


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


def unaudited_unwrap_lines(text: str) -> list[int]:
    test_lines = test_line_numbers(text)
    code, code_lines = _code_chars(text)
    return [
        code_lines[match.start()]
        for match in re.finditer(r"\.\s*unwrap\s*\(\s*\)", code)
        if code_lines[match.start()] not in test_lines
    ]


def cmd_unwrap_audit(_args: argparse.Namespace) -> int:
    root = repo_root()
    violations: list[str] = []
    for path in iter_rust_files(root):
        full = os.path.join(root, path)
        with open(full, encoding="utf-8") as fh:
            text = fh.read()
        if is_excluded_path(path) or is_generated(text):
            continue
        for line in unaudited_unwrap_lines(text):
            violations.append(f"{path}:{line}: production .unwrap() is unaudited")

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

    # 2. Per-file pure-LOC gate — touched files only.
    touched = touched_rust_files(root, base)
    if not touched:
        print(f"[gate] no touched .rs files vs {base} — nothing to gate")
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

    p_gate = sub.add_parser("gate", help="PR gate (touched files + register + monotonicity)")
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
