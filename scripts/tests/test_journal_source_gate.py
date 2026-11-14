"""Exercise the journal policy through the same source gate CI runs."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Final

GATE: Final = Path(__file__).resolve().parents[1] / "check_loc.py"


class JournalSourceGate(unittest.TestCase):
    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        for crate in (
            "cerastream",
            "cerastream-core",
            "cerastream-hal",
            "cerastream-transport",
            "cerastream-bitrate",
        ):
            (self.root / "crates" / crate / "src").mkdir(parents=True)

    def run_gate(self) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(GATE), "gate", "--base", "origin/main"],
            cwd=self.root,
            text=True,
            capture_output=True,
            check=False,
            timeout=10,
        )

    def test_gate_rejects_bare_stderr_in_feature_gated_production(self) -> None:
        (self.root / "crates/cerastream-transport/src/lib.rs").write_text(
            "mod diagnostics;\n"
            "#[cfg(test)]\nmod tests {\n    // mod diagnostics;\n}\n",
            encoding="utf-8",
        )
        rel = Path("crates/cerastream-transport/src/diagnostics.rs")
        (self.root / rel).write_text(
            '#[cfg(feature = "rist")]\nfn report() { eprintln!("warning"); }\n',
            encoding="utf-8",
        )

        result = self.run_gate()

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"{rel}:2: bare eprintln! bypasses journal severity", result.stdout)

    def test_gate_accepts_test_diagnostics_and_production_lookalikes(self) -> None:
        src = self.root / "crates/cerastream/src"
        (src / "lib.rs").write_text(
            'fn report() { jlog!(Warning, r#"eprintln!("in text")"#); }\n'
            '// eprintln!("in a comment");\n'
            '#[cfg(test)]\nmod inline { fn report() { eprintln!("inline"); } }\n'
            '#[cfg(test)]\nmod detached;\n'
            '#[cfg(test)]\n#[path = "fixture.rs"]\nmod named;\n',
            encoding="utf-8",
        )
        for rel in ("detached/mod.rs", "detached/child.rs", "fixture.rs",
                    "tests/sample.rs", "examples/sample.rs"):
            path = src / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            text = 'fn report() { eprintln!("test fixture"); }\n'
            if rel == "detached/mod.rs":
                text += "mod child;\n"
            path.write_text(text, encoding="utf-8")

        result = self.run_gate()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
