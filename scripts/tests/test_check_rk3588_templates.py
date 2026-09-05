from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check_rk3588_templates.py"
SPEC = importlib.util.spec_from_file_location("check_rk3588_templates", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class Rk3588TemplateGateTest(unittest.TestCase):
    def test_negative_control_catches_injected_software_factory(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory) / "rk3588_injected.rs"
            fixture.write_text('ElementSpec::new("videoconvert")\n', encoding="utf-8")
            self.assertEqual(MODULE.violations([fixture]), [f"{fixture}:videoconvert"])

    def test_mppjpegdec_is_not_confused_with_software_jpegdec(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory) / "rk3588_valid.rs"
            fixture.write_text('ElementSpec::new("mppjpegdec")\n', encoding="utf-8")
            self.assertEqual(MODULE.violations([fixture]), [])


if __name__ == "__main__":
    unittest.main()
