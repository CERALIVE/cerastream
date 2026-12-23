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
