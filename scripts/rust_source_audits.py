"""Repository audits for Rust production code."""

from __future__ import annotations

import os
import re
from collections.abc import Iterator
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


_ITEM: Final = re.compile(
    r"(?P<attrs>(?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?\bmod\s+(?P<name>\w+)\s*(?P<body>[;{])"
    r"|\binclude!\s*(?P<include>\()|(?P<brace>[{}])"
)
_PATH: Final = re.compile(r"\bpath\s*(=)")
_LITERAL: Final = re.compile(r'[=(]\s*"([^"]+)"')


def _is_root(path: Path) -> bool:
    return path.name in ("main.rs", "lib.rs", "build.rs") or path.parent.name == "bin"


def _declared_files(
    path: Path, source: str, sources: dict[Path, str]
) -> Iterator[tuple[list[Path], bool]]:
    """Yield the files each `mod name;` or `include!` of `path` means, and whether it ships."""
    excluded = test_line_numbers(source)
    code, lines, offsets = code_chars(source)
    homes = [path.parent]
    if not _is_root(path) and path.stem != "mod":
        homes.insert(0, path.with_suffix(""))  # its parent only if #[path] loaded it
    blocks: list[str] = []
    for item in _ITEM.finditer(code):
        if item["brace"] == "}":
            del blocks[-1:]
            continue
        if item["brace"] or item["body"] == "{":
            blocks.append(item["name"] or "")
            continue
        inline = [name for name in blocks if name]
        if item["include"]:
            marks = [item.start("include")]
        else:
            marks = [m.start(1) for m in _PATH.finditer(code, *item.span("attrs"))]
        quoted = [m[1] for at in marks if (m := _LITERAL.match(source, offsets[at]))]
        bases = [home.joinpath(*inline) for home in homes]
        paths = [b / q for b in (bases if inline and item["name"] else [path.parent]) for q in quoted]
        if item["name"] and not re.search(r"#\[\s*path\b", item["attrs"]):
            paths += [b / f for b in bases for f in (f"{item['name']}.rs", f"{item['name']}/mod.rs")]
        files = [p for p in (Path(os.path.normpath(p)) for p in paths) if p in sources]
        ships = lines[item.start()] not in excluded
        yield files if ships else files[:1], ships


def shipped_files(sources: dict[Path, str]) -> set[Path]:
    """Files a product is built from: every crate root, and what it declares outside tests.

    A file nothing declares counts as a root, so an unknown layout is audited.
    """
    links: dict[Path, set[Path]] = {path: set() for path in sources}
    declared: set[Path] = set()
    for path, source in sources.items():
        for files, ships in _declared_files(path, source, sources):
            declared.update(files)
            if ships:
                links[path].update(files)
    reached: set[Path] = set()
    pending = [path for path in sources if path not in declared or _is_root(path)]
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
