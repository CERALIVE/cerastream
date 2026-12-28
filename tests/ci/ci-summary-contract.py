#!/usr/bin/env python3
"""Run the real `CI summary` step against every dependency outcome, and check that the
Rust gate's parts add up to the whole suite. Requires PyYAML.

The summary is the one check branch protection can require, so its script is the
gate: red on a failed or cancelled dependency, red on a skipped dependency once
change detection reported code, green on a documentation-only skip.
"""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


WORKFLOW = Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"
# Change-detection verdicts (`needs.changes.outputs.code`) under which one gated
# job reporting this result must turn the summary red.
RED_WHEN = {
    "success": set(),
    "skipped": {"true"},
    "failure": {"true", "false"},
    "cancelled": {"true", "false"},
}


class CiSummaryContract(unittest.TestCase):
    def setUp(self) -> None:
        workflow = yaml.load(WORKFLOW.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
        self.jobs = workflow["jobs"]
        self.summary = self.jobs["ci-summary"]
        (self.step,) = [step for step in self.summary["steps"] if "run" in step]
        self.gated = [job for job in self.summary["needs"] if job != "changes"]

    def run_summary(self, code: str, results: list[str]) -> int:
        env = {**os.environ, "CODE_CHANGED": code, "RESULTS": " ".join(results)}
        return subprocess.run(
            ["bash", "-e", "-c", self.step["run"]],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        ).returncode

    def test_summary_always_runs_and_needs_every_job(self) -> None:
        self.assertEqual(self.summary["if"], "always()")
        self.assertEqual(set(self.summary["needs"]), set(self.jobs) - {"ci-summary"})

    def test_step_reads_dependency_results_and_change_verdict(self) -> None:
        self.assertEqual(
            self.step["env"],
            {
                "RESULTS": "${{ join(needs.*.result, ' ') }}",
                "CODE_CHANGED": "${{ needs.changes.outputs.code }}",
            },
        )

    def test_each_gated_job_outcome_under_each_verdict(self) -> None:
        # A code change runs every gate; a documentation-only change skips them all.
        for code, others in (("true", "success"), ("false", "skipped")):
            for outcome, red_codes in RED_WHEN.items():
                for index, job in enumerate(self.gated):
                    results = ["success"] + [others] * len(self.gated)
                    results[index + 1] = outcome
                    with self.subTest(code=code, job=job, outcome=outcome):
                        red = self.run_summary(code, results) != 0
                        self.assertEqual(red, code in red_codes)

    def test_failed_change_detection_is_red(self) -> None:
        # A failed `changes` job publishes no verdict and every gate skips.
        self.assertNotEqual(self.run_summary("", ["failure"] + ["skipped"] * len(self.gated)), 0)


class DeviceSrtContainer(unittest.TestCase):
    """Check the device job from the independent contracts job, even if it disappears."""

    def setUp(self) -> None:
        jobs = yaml.load(WORKFLOW.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)["jobs"]
        self.changes = jobs["changes"]
        self.device = jobs["ceralive-srt"]
        self.pin = Path("ci/cross/target-suite.env")
        self.declared = (WORKFLOW.parents[2] / self.pin).read_text(encoding="utf-8")
        self.assertIn("ceralive-srt", jobs["ci-summary"]["needs"])

    def test_required_native_container(self) -> None:
        self.assertEqual(self.device["needs"], "changes")
        self.assertEqual(self.device["if"], "needs.changes.outputs.code == 'true'")
        self.assertEqual(self.device["timeout-minutes"], "45")
        self.assertEqual(self.device["runs-on"], "ubuntu-24.04")
        self.assertEqual(
            self.device.get("container"), {"image": "debian:${{ needs.changes.outputs.suite }}-slim"}
        )
        self.assertEqual(self.device["defaults"]["run"]["shell"], "bash")
        self.assertNotIn("continue-on-error", self.device)
        self.assertNotIn("permissions", self.device)
        for step in self.device["steps"]:
            self.assertNotIn("if", step)
            self.assertNotIn("continue-on-error", step)
            self.assertNotIn("shell", step)

    def test_device_setup_and_execution_are_required(self) -> None:
        steps = self.device["steps"]
        bootstrap, checkout, trust = steps[:3]
        self.assertIn("apt-get update", bootstrap["run"].splitlines())
        self.assertIn("git", bootstrap["run"].split())
        self.assertTrue(checkout["uses"].startswith("actions/checkout@"))
        self.assertEqual(checkout["with"], {"persist-credentials": "false"})
        self.assertIn('safe.directory "$GITHUB_WORKSPACE"', trust["run"])
        self.assertIn('git rev-parse --verify HEAD)" = "$GITHUB_SHA"', trust["run"])
        commands = [step["run"].strip() for step in steps if "run" in step]
        for forbidden in ("sudo", "ci/apt-install.sh", "v4l2loopback-dkms", "linux-headers-"):
            self.assertNotIn(forbidden, "\n".join(commands))
        (deps,) = [s for s in commands if s.startswith("apt-get install")]
        for package in ("gdb", "python3-yaml", "clang", "libclang-dev", "pkg-config", "ffmpeg"):
            self.assertIn(package, deps.split())
        self.assertIn("bash tests/ci/srt-installer-entrypoint.sh", commands)
        self.assertIn("python3 tests/ci/ceralive-srt-contract.py", "\n".join(commands).splitlines())
        self.assertIn("ci/cross/install-ceralive-srt.sh amd64", commands)
        self.assertIn("ci/build-fallbackswitch.sh", commands)
        self.assertEqual(commands[-1], 'python3 ci/ceralive_srt.py "$RUNNER_TEMP/srt.deb"')

    def test_device_caches_cannot_restore_host_builds(self) -> None:
        caches = [s["with"] for s in self.device["steps"] if s.get("uses", "").startswith("actions/cache@")]
        self.assertEqual(len(caches), 2)
        for cache in caches:
            self.assertNotIn("restore-keys", cache)
            self.assertIn("ceralive-srt-debian-${{ needs.changes.outputs.suite }}", cache["key"])
            self.assertIn("${{ runner.arch }}", cache["key"])
            self.assertIn("${{ steps.rust_toolchain.outputs.fingerprint }}", cache["key"])
            self.assertIn("ci/cross/target-suite.env", cache["key"])
        (cargo,) = [cache for cache in caches if "target" in cache["path"].splitlines()]
        for pin in ("Cargo.lock", "ci/cross/ceralive-srt.env", "ci/cross/install-ceralive-srt.sh"):
            self.assertIn(pin, cargo["key"])

    def test_mixed_gstreamer_runtime_is_rejected(self) -> None:
        (script,) = [s["run"] for s in self.device["steps"] if "dpkg-query" in s.get("run", "")]
        (minor,) = [
            line.split("=", 1)[1]
            for line in self.declared.splitlines()
            if line.startswith("GST_RUNTIME_MINOR=")
        ]
        # Exercise the job's own guard without querying the developer's packages.
        stubs = """
        dpkg-query() {
          if [[ "$2" == -f=* ]]; then
            if [[ "$3" == "$WRONG_PACKAGE" ]]; then echo 0.0.1; else echo "$EXPECTED_MINOR.2-1"; fi
          fi
        }
        sha256sum() { :; }
        readelf() { echo 'Build ID: fixture'; }
        """
        for wrong in ("", "libgstreamer1.0-0", "libgstreamer-plugins-base1.0-0", "gstreamer1.0-plugins-bad"):
            with self.subTest(wrong=wrong):
                result = subprocess.run(
                    ["bash", "-e", "-c", stubs + script],
                    cwd=WORKFLOW.parents[2],
                    env={"PATH": "/usr/bin:/bin", "WRONG_PACKAGE": wrong, "EXPECTED_MINOR": minor},
                    capture_output=True,
                    text=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(result.returncode, int(bool(wrong)), result.stderr)
                if wrong:
                    self.assertIn(f"{wrong} 0.0.1:", result.stderr)

    def test_suite_output_is_one_declared_codename_or_fails_closed(self) -> None:
        self.assertEqual(self.changes["outputs"].get("suite"), "${{ steps.suite.outputs.suite }}")
        (producer,) = [step for step in self.changes["steps"] if step.get("id") == "suite"]
        self.assertNotIn("if", producer)
        self.assertNotIn("continue-on-error", producer)
        (suite,) = [
            line.split("=", 1)[1] for line in self.declared.splitlines() if line.startswith("TARGET_SUITE=")
        ]
        for value, expected in (
            (self.declared, suite),
            ("# TARGET_SUITE=unused\nTARGET_SUITE=example\n", "example"),
            (None, None),
            ("GLIBC_FLOOR=2.41\n", None),
            ("TARGET_SUITE=\n", None),
            ("TARGET_SUITE=one\nTARGET_SUITE=two\n", None),
            ("TARGET_SUITE=one\nsuite=two\n", None),
            ("TARGET_SUITE=one/other:tag\n", None),
            ("TARGET_SUITE=$(echo wrong)\n", None),
            ("TARGET_SUITE=one two\n", None),
        ):
            with self.subTest(value=value), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                pin = root / self.pin
                pin.parent.mkdir(parents=True)
                if value is not None:
                    pin.write_text(value, encoding="utf-8")
                output = root / "outputs"
                result = subprocess.run(
                    ["bash", "-e", "-c", producer["run"]],
                    cwd=root,
                    env={"PATH": "/usr/bin:/bin", "GITHUB_OUTPUT": str(output), "TARGET_SUITE": "override"},
                    capture_output=True,
                    text=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(result.returncode == 0, expected is not None, result.stderr)
                self.assertEqual(
                    output.read_text() if output.exists() else "",
                    f"suite={expected}\n" if expected else "",
                )


class RustGateParts(unittest.TestCase):
    def setUp(self) -> None:
        workflow = yaml.load(WORKFLOW.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
        self.job = workflow["jobs"]["rust"]

    def test_slices_cover_the_suite_exactly_once(self) -> None:
        checks, *slices = self.job["strategy"]["matrix"]["part"]
        self.assertEqual(checks, "checks")
        self.assertEqual(
            slices,
            [f"{n}/{len(slices)}" for n in range(1, len(slices) + 1)],
            "every test slice must run exactly once",
        )

    def test_every_condition_selects_checks_or_all_slices(self) -> None:
        # A mistyped condition would skip its step on every runner and stay green.
        conditions = {step["if"] for step in self.job["steps"] if "if" in step}
        self.assertEqual(conditions, {"matrix.part == 'checks'", "matrix.part != 'checks'"})
        (suite,) = [step for step in self.job["steps"] if "--partition" in step.get("run", "")]
        self.assertEqual(suite["if"], "matrix.part != 'checks'")
        self.assertEqual(
            suite["run"],
            "cargo nextest run --all --profile ci --partition slice:${{ matrix.part }}",
        )


if __name__ == "__main__":
    unittest.main()
