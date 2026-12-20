"""Repository audits for Rust production code."""

from __future__ import annotations

import os
import re
from pathlib import Path
from typing import Final

from rust_source import code_chars, test_line_numbers

JOURNAL_CRATES: Final = (
    "cerastream",
    "cerastream-core",
    "cerastream-hal",
    "cerastream-transport",
    "cerastream-bitrate",
)


def is_excluded_path(path: str) -> bool:
    parts = path.replace("\\", "/").split("/")
    return "tests" in parts[:-1]  # any DIRECTORY named tests (not a `tests.rs` module)


def is_generated(text: str) -> bool:
    header = "\n".join(text.splitlines()[:5]).lower()
    return any(m in header for m in ("@generated", "do not edit", "auto-generated"))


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



def unaudited_unwrap_lines(text: str) -> list[int]:
    test_lines = test_line_numbers(text)
    code, code_lines, _ = code_chars(text)
    return [
        code_lines[match.start()]
        for match in re.finditer(r"\.\s*unwrap\s*\(\s*\)", code)
        if code_lines[match.start()] not in test_lines
    ]


_DECLARATION: Final = re.compile(
    r"(?P<attrs>(?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?\bmod\s+(?P<name>\w+)\s*;"
    r"|\binclude!\s*(?P<open>\()\s*(?P<close>\))"
)
_PATH_ATTRIBUTE: Final = re.compile(r"\bpath\s*(?P<open>=)\s*(?P<close>\])")


def _declared_files(
    path: Path, name: str, sources: dict[Path, str], *, shipped: bool
) -> set[Path]:
    """The file `mod name;` in `path` means, or for shipped code all it could mean."""
    own = path.parent if path.stem in ("main", "lib", "mod") else path.with_suffix("")
    for base in (own, path.parent):  # the second for a file reached through #[path]
        for candidate in (base / f"{name}.rs", base / name / "mod.rs"):
            if candidate in sources:
                return {candidate}
    if not shipped:
        return set()
    return {  # declared inside an inline module
        p
        for p in sources
        if path.parent in p.parents and (p.match(f"{name}.rs") or p.match(f"{name}/mod.rs"))
    }


def shipped_files(sources: dict[Path, str]) -> set[Path]:
    """Files a product is built from: every crate root, and what it declares outside tests.

    A file nothing declares counts as a root, so an unknown layout is audited.
    """
    links: dict[Path, set[Path]] = {}
    declared: set[Path] = set()
    for path, source in sources.items():
        excluded = test_line_numbers(source)
        code, lines, offsets = code_chars(source)
        links[path] = set()
        for match in _DECLARATION.finditer(code):
            shipped = lines[match.start()] not in excluded
            quoted = match if match["open"] else _PATH_ATTRIBUTE.search(code, *match.span("attrs"))
            if quoted:
                value = source[offsets[quoted.start("open")] + 1 : offsets[quoted.start("close")]]
                literal = re.fullmatch(r'\s*"([^"]+)"\s*', value)
                files = {Path(os.path.normpath(path.parent / literal[1]))} if literal else set()
            else:
                files = _declared_files(path, match["name"], sources, shipped=shipped)
            declared |= files
            if shipped:
                links[path] |= files & sources.keys()
    reached: set[Path] = set()
    pending = [
        path
        for path in sources
        if path not in declared
        or path.name in ("main.rs", "lib.rs", "build.rs")
        or path.parent.name == "bin"
    ]
    while pending:
        path = pending.pop()
        if path not in reached:
            reached.add(path)
            pending.extend(links[path])
    return reached


def unwrap_violations(root: str) -> list[str]:
    """Report direct production unwrap calls within the existing audit scope."""
    violations: list[str] = []
    sources = {
        Path(path): (Path(root) / path).read_text(encoding="utf-8")
        for path in iter_rust_files(root)
    }
    shipped = shipped_files(sources)
    for path, text in sources.items():
        if is_excluded_path(str(path)) or is_generated(text):
            continue
        if path not in shipped:
            continue
        for line in unaudited_unwrap_lines(text):
            violations.append(f"{path}:{line}: production .unwrap() is unaudited")
    return violations


def journal_violations(root: Path) -> list[str]:
    """Report direct stderr macros in the crates covered by journal severity."""
    violations: list[str] = []
    sources: dict[Path, str] = {}
    for crate in JOURNAL_CRATES:
        src = root / "crates" / crate / "src"
        if not src.is_dir():
            violations.append(f"{src.relative_to(root)}: journal source directory is missing")
        for path in sorted(src.rglob("*.rs")):
            dirs = path.relative_to(src).parts[:-1]
            if "tests" not in dirs and "examples" not in dirs:
                sources[path] = path.read_text(encoding="utf-8")

    shipped = shipped_files(sources)
    for path, source in sources.items():
        if path not in shipped:
            continue
        excluded = test_line_numbers(source)
        code, lines, _ = code_chars(source)
        for match in re.finditer(r"\beprintln\s*!", code):
            line = lines[match.start()]
            if line not in excluded:
                violations.append(
                    f"{path.relative_to(root)}:{line}: bare eprintln! bypasses journal severity; use jlog!"
                )
    return violations
