#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

python3 - <<'PY'
import posixpath
from pathlib import Path
import re
import sys

import yaml

# This repository uses only root-anchored files and directory prefixes.
owners = []
for line in Path(".github/CODEOWNERS").read_text().splitlines():
    fields = line.partition("#")[0].split()
    if not fields:
        continue
    pattern, *users = fields
    if not re.fullmatch(r"/[\w./-]+", pattern):
        sys.exit(f"Unsupported CODEOWNERS pattern: {pattern}")
    owners.append((pattern[1:], users))

required = {".github/CODEOWNERS", ".config/nextest.toml", "deny.toml",
            "clippy.toml", "legacy-loc-debt.txt"}
# Match literal script arguments (including docker run), plus extensionless
# paths invoked directly or through an interpreter.
script = re.compile(r"""(?:^|[\s;|&('"])([\w./-]+\.(?:sh|bash|py|pl|rb|js|mjs|cjs|ts|ps1))(?=$|[\s;|&)'"])""")
command = re.compile(
    r"""(?:^|[;|&]|\$\()\s*(?:(?:bash|sh|python3?|node|bun|source|\.)\s+)?"""
    r"""['"]?((?:[\w.-]+/)+[\w.-]+)(?=$|[\s;|&)'"])"""
)
for path in Path(".github/workflows").glob("*.yml"):
    required.add(str(path))
    workflow = yaml.load(path.read_text(), Loader=yaml.BaseLoader)
    default_dir = workflow.get("defaults", {}).get("run", {}).get("working-directory", ".")
    for job in workflow["jobs"].values():
        job_dir = job.get("defaults", {}).get("run", {}).get("working-directory", default_dir)
        for step in job.get("steps", []):
            directory = step.get("working-directory", job_dir)
            for line in step.get("run", "").replace("\\\n", "").splitlines():
                if line.lstrip().startswith("#"):
                    continue
                for name in script.findall(line) + command.findall(line):
                    if not name.startswith("/"):
                        required.add(posixpath.normpath(posixpath.join(directory, name)))

missing = []
for name in sorted(required):
    users = []
    for pattern, assigned in owners:
        if name == pattern or (pattern.endswith("/") and name.startswith(pattern)):
            users = assigned
    if "@andrescera" not in users:
        missing.append(name)
if missing:
    sys.exit("Missing @andrescera in CODEOWNERS: " + ", ".join(missing))
print(f"CODEOWNERS coverage: PASS ({len(required)} paths)")
PY
