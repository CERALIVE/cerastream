"""Lex Rust source and identify test-only regions for the source gates."""

from __future__ import annotations

import re


# --------------------------------------------------------------------------- #
# Lexer: yield only "code" characters (outside comments / strings / char       #
# literals), each tagged with its 1-based source line. Everything a naive scan  #
# could mistake for test code ; `#[cfg(test)]` text, braces, semicolons ; that  #
# lives inside a comment or string therefore never reaches the classifier.      #
# --------------------------------------------------------------------------- #
def code_chars(text: str) -> tuple[str, list[int], list[int]]:
    """Return code characters with parallel 1-based lines and source offsets."""
    chars: list[str] = []
    lines: list[int] = []
    offsets: list[int] = []
    i = 0
    n = len(text)
    line = 1
    while i < n:
        c = text[i]
        if c == "\n":
            chars.append(c)
            lines.append(line)
            offsets.append(i)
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
            # Emit lifetime and label quotes as ordinary code.
        chars.append(c)
        lines.append(line)
        offsets.append(i)
        i += 1
    return "".join(chars), lines, offsets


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
        return (j, line_inc)  # unterminated ; consume to EOF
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
    m = re.match(r"cfg\s*\((.*)\)\s*$", s, re.S)  # cfg( ... ) ; NOT cfg_attr(
    if not m:
        return False
    return _requires_test("".join(m.group(1).split()))


def _requires_test(pred: str) -> bool:
    """True iff the predicate (without spaces) can only hold when `test` does."""
    m = re.fullmatch(r"(all|any)\((.*)\)", pred)
    if not m:
        return pred == "test"
    parts, depth = [""], 0
    for ch in m.group(2):
        depth += (ch == "(") - (ch == ")")
        if ch == "," and depth == 0:
            parts.append("")
        else:
            parts[-1] += ch
    needs = [_requires_test(part) for part in parts if part]
    return any(needs) if m.group(1) == "all" else bool(needs) and all(needs)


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
    code, line_of, _ = code_chars(text)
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
