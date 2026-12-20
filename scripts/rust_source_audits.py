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


def test_module_paths(sources: dict[Path, str]) -> set[Path]:
    """Files and directories of modules declared only under `#[cfg(test)]`.

    A file that a shipped `mod` declares too is production and stays out.
    """
    test_only: set[Path] = set()
    shipped: set[Path] = set()
    for path, source in sources.items():
        excluded = test_line_numbers(source)
        code, lines, offsets = code_chars(source)
        for match in re.finditer(
            r"(?:#\[path\s*(=)\s*(\])\s*)?(?:pub(?:\([^)]*\))?\s+)?\bmod\s+(\w+)\s*;",
            code,
        ):
            found = test_only if lines[match.start()] in excluded else shipped
            if match[1]:
                value = source[offsets[match.start(1)] + 1 : offsets[match.start(2)]]
                literal = re.fullmatch(r'\s*"([^"]+)"\s*', value)
                if literal:
                    found.add(Path(os.path.normpath(path.parent / literal[1])))
            else:
                parent = path.parent if path.stem in ("main", "lib", "mod") else path.with_suffix("")
                found.update((parent / (match[3] + ".rs"), parent / match[3]))
    return test_only - shipped


def unwrap_violations(root: str) -> list[str]:
    """Report direct production unwrap calls within the existing audit scope."""
    violations: list[str] = []
    sources = {
        Path(path): (Path(root) / path).read_text(encoding="utf-8")
        for path in iter_rust_files(root)
    }
    test_modules = test_module_paths(sources)
    for path, text in sources.items():
        if is_excluded_path(str(path)) or is_generated(text):
            continue
        if path in test_modules or test_modules.intersection(path.parents):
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

    test_modules = test_module_paths(sources)
    for path, source in sources.items():
        if path in test_modules or test_modules.intersection(path.parents):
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
