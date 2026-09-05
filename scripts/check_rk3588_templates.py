#!/usr/bin/env python3
from __future__ import annotations

import re
import sys
from pathlib import Path

FACTORY = re.compile(r'ElementSpec::new\("(?P<factory>[^"]+)"\)')
BANNED = re.compile(r"^(?:avdec_.*|jpegdec|videoconvert|x264enc)$")


def violations(paths: list[Path]) -> list[str]:
    found: list[str] = []
    for path in paths:
        for match in FACTORY.finditer(path.read_text(encoding="utf-8")):
            factory = match.group("factory")
            if BANNED.fullmatch(factory):
                found.append(f"{path}:{factory}")
    return found


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    paths = sorted((root / "crates/cerastream-core/src/graph/templates").glob("rk3588*.rs"))
    found = violations(paths)
    if found:
        print("RK3588 template software pixel factory violation:", file=sys.stderr)
        print("\n".join(found), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
