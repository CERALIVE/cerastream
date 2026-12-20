#!/usr/bin/env python3
"""Fixture tests for the pure-LOC classifier (scripts/check_loc.py).

These are the tool's OWN correctness tests — ordinary TDD, not characterization.
They prove the four classification edge cases the plan (Todo 6) names explicitly:

  1. nested #[cfg(test)] modules            -> nested_cfg_test.rs
  2. #[cfg_attr(test, ...)] / cfg(not(test)) -> cfg_attr.rs
  3. #[cfg(test)]-lookalikes in comments / raw strings / char literals
                                             -> lookalike.rs
  4. generated / test-path exclusion         -> tests/ + @generated fixtures

Run: python3 -m unittest discover -s scripts/tests   (stdlib only, no deps).
"""

import os
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPTS_DIR = os.path.dirname(HERE)
FIXTURES = os.path.join(HERE, "fixtures")
sys.path.insert(0, SCRIPTS_DIR)

import check_loc  # noqa: E402
import rust_source_audits  # noqa: E402


def _read(name):
    with open(os.path.join(FIXTURES, name), encoding="utf-8") as fh:
        return fh.read()


def _line_no(text, needle):
    """1-based line number of the first line containing `needle`."""
    for idx, line in enumerate(text.splitlines(), start=1):
        if needle in line:
            return idx
    raise AssertionError(f"needle not found: {needle!r}")


class NestedCfgTest(unittest.TestCase):
    def setUp(self):
        self.text = _read("nested_cfg_test.rs")
        self.test_lines = check_loc.test_line_numbers(self.text)

    def test_production_before_block_is_pure(self):
        for needle in ("pub struct Config", "pub fn admit", "cfg.bitrate > 0"):
            self.assertNotIn(
                _line_no(self.text, needle), self.test_lines,
                f"{needle!r} is production and must count toward pure LOC",
            )

    def test_outer_and_nested_block_fully_excluded(self):
        for needle in ("mod tests", "mod inner", "fn helper", "42", "admits_positive"):
            self.assertIn(
                _line_no(self.text, needle), self.test_lines,
                f"{needle!r} is inside a #[cfg(test)] block and must be excluded",
            )

    def test_lookalike_in_header_comment_is_pure(self):
        # The comment line carrying two #[cfg(test)] tokens is production text.
        self.assertNotIn(_line_no(self.text, "ON THIS COMMENT LINE"), self.test_lines)

    def test_pure_less_than_physical(self):
        self.assertLess(check_loc.pure_loc(self.text), check_loc.physical_loc(self.text))


class CfgAttrIsProduction(unittest.TestCase):
    def setUp(self):
        self.text = _read("cfg_attr.rs")

    def test_nothing_excluded(self):
        self.assertEqual(check_loc.test_line_numbers(self.text), set())

    def test_pure_equals_physical(self):
        self.assertEqual(check_loc.pure_loc(self.text), check_loc.physical_loc(self.text))

    def test_cfg_not_test_is_production(self):
        self.assertNotIn(
            _line_no(self.text, "real_only"),
            check_loc.test_line_numbers(self.text),
        )


class LookalikeText(unittest.TestCase):
    def setUp(self):
        self.text = _read("lookalike.rs")
        self.test_lines = check_loc.test_line_numbers(self.text)

    def test_real_block_excluded(self):
        for needle in ("mod real_tests", "fn it_runs", "assert_eq!(super::also_production"):
            self.assertIn(_line_no(self.text, needle), self.test_lines)

    def test_comment_and_string_lookalikes_are_pure(self):
        for needle in (
            "This comment mentions",          # // comment with #[cfg(test)] { } ;
            "A raw string literal",            # raw string with #[cfg(test)]
            "unbalanced braces",               # raw string with } } } ;;;
            "inline string with",              # normal string with braces/semis
            "block comment with",              # /* */ with #[cfg(test)] { } ;
            "brace_char",                      # char literal '{'
        ):
            self.assertNotIn(
                _line_no(self.text, needle), self.test_lines,
                f"{needle!r} is a lookalike and must be pure",
            )

    def test_production_fns_are_pure(self):
        for needle in ("pub fn describe", "pub fn also_production", "123"):
            self.assertNotIn(_line_no(self.text, needle), self.test_lines)


class UnwrapAudit(unittest.TestCase):
    def test_rejects_production_and_excludes_test_or_lookalike_calls(self):
        text = """fn production() { value.unwrap(); }
// ignored.unwrap()
const TEXT: &str = ".unwrap()";
#[cfg(test)]
mod tests { fn assertion() { value.unwrap(); } }
"""
        self.assertEqual(check_loc.unaudited_unwrap_lines(text), [1])

    def _violations(self, files):
        with tempfile.TemporaryDirectory() as root:
            for name, text in files.items():
                path = os.path.join(root, "crates", "x", "src", name)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(text)
            return rust_source_audits.unwrap_violations(root)

    def test_excludes_files_compiled_only_for_tests(self):
        call = "fn f() { value.unwrap(); }\n"
        self.assertEqual(
            self._violations(
                {
                    "lib.rs": "mod startup;\n#[cfg(test)]\nmod checks;\n",
                    "checks.rs": "mod nested;\n" + call,
                    "checks/nested.rs": call,
                    "startup.rs": (
                        "#[cfg(test)]\nmod tests;\n"
                        '#[cfg(test)]\n#[path = "startup/probe_tests.rs"]\nmod probe_tests;\n'
                    ),
                    "startup/tests.rs": call,
                    "startup/probe_tests.rs": '#[path = "../checks.rs"]\nmod checks;\n' + call,
                }
            ),
            [],
        )

    def test_rejects_files_that_also_ship(self):
        call = "fn f() { value.unwrap(); }\n"
        shipped = {
            "plain.rs": "mod plain;",
            "commented.rs": "// #[cfg(test)] mod commented;\nmod commented;",
            "optional.rs": '#[cfg(all(unix, any(test, feature = "probe")))]\nmod optional;',
            "shared.rs": "mod shared;",
            "checks/live.rs": '#[path = "checks/live.rs"]\n#[allow(dead_code)]\nmod live;',
            "arch/arm.rs": "mod arch {\n    pub mod arm;\n}",
            "arch/neon/mod.rs": "mod arch {\n    pub mod neon;\n}",
            "bin/tool.rs": "",
            "pasted.rs": 'include!("pasted.rs");',
        }
        in_tests = "".join(
            f'#[cfg(test)]\n#[path = "{name}"]\nmod t{index};\n'
            for index, name in enumerate(shipped)
            if name not in ("plain.rs", "commented.rs", "optional.rs")
        )
        lib = "#[cfg(test)]\nmod checks;\n" + "\n".join(shipped.values()) + "\n" + in_tests
        found = self._violations(
            {"lib.rs": lib, "checks.rs": call, **dict.fromkeys(shipped, call)}
        )
        self.assertEqual(
            {line.split("src/")[1].split(":")[0] for line in found}, set(shipped)
        )


    def test_resolves_a_module_file_the_way_rustc_does(self):
        call = "fn f() { value.unwrap(); }\n"
        layouts = {
            "inside an inline module": (
                {
                    "lib.rs": 'mod arch {\n    #[path = "arm.rs"]\n    mod backend;\n    mod arm64;\n}\n'
                    '#[cfg(test)]\n#[path = "arch/arm.rs"]\nmod t0;\n'
                    '#[cfg(test)]\n#[path = "arch/arm64.rs"]\nmod t1;\n'
                    '#[cfg(test)]\n#[path = "arm64.rs"]\nmod t2;\n',
                    "arch/arm.rs": call,
                    "arch/arm64.rs": call,
                    "arm64.rs": call,
                },
                ["arch/arm.rs", "arch/arm64.rs"],
            ),
            "under a conditional path": (
                {
                    "lib.rs": '#[cfg_attr(unix, path = "unix.rs")]\nmod platform;\n'
                    '#[cfg(test)]\n#[path = "unix.rs"]\nmod t0;\n',
                    "platform.rs": call,
                    "unix.rs": call,
                },
                ["platform.rs", "unix.rs"],
            ),
            "with the same name as a test helper": (
                {
                    "lib.rs": "mod audio {\n    mod helpers;\n}\n#[cfg(test)]\nmod checks;\n",
                    "audio/helpers.rs": call,
                    "checks.rs": "mod helpers;\n",
                    "checks/helpers.rs": call,
                },
                ["audio/helpers.rs"],
            ),
            "from a file that #[path] loaded": (
                {
                    "lib.rs": '#[path = "boards/rock.rs"]\nmod board;\n'
                    '#[cfg(test)]\n#[path = "boards/pins.rs"]\nmod t0;\n',
                    "boards/rock.rs": "mod pins;\n",
                    "boards/pins.rs": call,
                },
                ["boards/pins.rs"],
            ),
        }
        for layout, (files, shipped) in layouts.items():
            with self.subTest(layout):
                found = [v.split("src/")[1].split(":")[0] for v in self._violations(files)]
                self.assertEqual(found, shipped)


class PathAndGeneratedExclusion(unittest.TestCase):
    def test_tests_dir_path_is_excluded(self):
        p = os.path.join(FIXTURES, "tests", "integration_like.rs")
        self.assertTrue(check_loc.is_excluded_path(p))

    def test_generated_marker_is_excluded(self):
        p = os.path.join(FIXTURES, "generated_sample.rs")
        self.assertTrue(check_loc.is_generated(_read("generated_sample.rs")))

    def test_measure_reports_zero_pure_for_excluded(self):
        p = os.path.join(FIXTURES, "tests", "integration_like.rs")
        m = check_loc.measure_file(p)
        self.assertEqual(m.pure, 0)
        self.assertTrue(m.excluded)
        self.assertGreater(m.physical, 0)

    def test_ordinary_src_path_not_excluded(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "crates", "x", "src")
            os.makedirs(src)
            p = os.path.join(src, "lib.rs")
            with open(p, "w", encoding="utf-8") as fh:
                fh.write("pub fn f() -> u32 { 1 }\n")
            self.assertFalse(check_loc.is_excluded_path(p))


class ThresholdBoundaries(unittest.TestCase):
    def test_classify_thresholds(self):
        # Derived from the constants, never hardcoded: what this pins is the
        # STRICTLY-GREATER boundary (a file exactly AT a threshold passes it), so
        # retuning WARN/FAIL can never silently reintroduce an off-by-one here.
        warn = check_loc.WARN_THRESHOLD
        fail = check_loc.FAIL_THRESHOLD
        self.assertLess(warn, fail, "the warn threshold must sit below the fail threshold")
        self.assertEqual(check_loc.classify_pure(warn), "ok")
        self.assertEqual(check_loc.classify_pure(warn + 1), "warn")
        self.assertEqual(check_loc.classify_pure(fail), "warn")
        self.assertEqual(check_loc.classify_pure(fail + 1), "fail")

    def test_thresholds_are_the_documented_values(self):
        # The gate's numbers are a published contract (docs/agents/pure-loc-gate-legacy-debt-register-todo-6.md, README.md, the
        # register header); pin them so a retune has to update the docs with it.
        self.assertEqual(check_loc.WARN_THRESHOLD, 750)
        self.assertEqual(check_loc.FAIL_THRESHOLD, 1000)


if __name__ == "__main__":
    unittest.main()
