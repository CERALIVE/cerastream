#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

python3 - <<'PY'
from pathlib import Path
import re
import sys

import yaml


def uses(node):
    if isinstance(node, yaml.MappingNode):
        for key, value in node.value:
            if key.value == "uses":
                yield value
            else:
                yield from uses(value)
    elif isinstance(node, yaml.SequenceNode):
        for item in node.value:
            yield from uses(item)


errors = []
for path in Path(".github/workflows").glob("*.yml"):
    text = path.read_text()
    # Source marks distinguish a trailing comment from part of a quoted ref.
    for node in uses(yaml.compose(text, Loader=yaml.BaseLoader)):
        ref = node.value
        if ref.startswith(("actions/", "./")):
            continue
        tail = text[node.end_mark.index:].partition("\n")[0]
        if not (re.fullmatch(r"[^@\s]+/[^\s@]+@[0-9a-fA-F]{40}", ref)
                and re.fullmatch(r"[ \t]+# v[0-9]+[ \t]*", tail)):
            errors.append(f"{path}:{node.start_mark.line + 1}: expected a full SHA and # v<major>: {ref}")
if errors:
    sys.exit("\n".join(errors))
print("Third-party action pins: PASS")
PY
