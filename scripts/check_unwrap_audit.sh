#!/usr/bin/env bash
set -euo pipefail

# The shared Rust lexer understands cfg(test), comments, strings, and generated files.
python3 scripts/check_loc.py unwrap-audit
