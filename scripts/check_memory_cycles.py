#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Run: python3 scripts/check_memory_cycles.py check|measure OUTPUT_DIR.

Fresh-process ownership gate and unfiltered resident measurements. No tuning API
is called here: CERASTREAM_ALLOCATOR_POLICY selects the product implementation.
"""

from __future__ import annotations

import csv
import os
import re
import statistics
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Final

ROOT: Final = Path(__file__).resolve().parents[1]
TEST: Final = "engine::memory_cycles::host_memory_cycles"
# --workspace, not -p: the same Cargo features as `cargo nextest run --all`, so CI
# reuses that test binary instead of compiling the engine again.
COMMAND: Final = (
    "cargo", "test", "--locked", "--workspace", "--bin", "cerastream",
    TEST, "--", "--exact", "--ignored", "--nocapture",
)
SAMPLE: Final = re.compile(r"^MEMORY-SAMPLE cycle=(\d+) rss_kib=(\d+) elapsed_us=(\d+)$", re.MULTILINE)
POOL: Final = re.compile(r"^OWNERSHIP cycle=(\d+) kind=pool created=(\d+) freed=(\d+) survivors=(\d+)$", re.MULTILINE)
POLICIES: Final = ("system", "arena", "thresholds", "trim", "combined")


@dataclass(frozen=True, slots=True)
class Sample:
    cycle: int
    rss_kib: int
    elapsed_us: int


@dataclass(frozen=True, slots=True)
class InvalidReceipt(Exception):
    reason: str


def validate(text: str, status: int, cycles: int, retained: bool) -> tuple[Sample, ...]:
    samples = tuple(Sample(*(int(value) for value in row)) for row in SAMPLE.findall(text))
    expected_cycles = list(range(1, cycles + 1))
    if [sample.cycle for sample in samples] != expected_cycles:
        raise InvalidReceipt("missing, duplicate, or reordered samples")
    pools = tuple(tuple(int(value) for value in row) for row in POOL.findall(text))
    if [row[0] for row in pools] != expected_cycles:
        raise InvalidReceipt("missing, duplicate, or reordered pool counters")
    previous_created = 0
    for cycle, created, freed, survivors in pools:
        expected = cycle if retained else 0
        if created <= previous_created or freed > created or survivors != created - freed or survivors != expected:
            raise InvalidReceipt(f"invalid ownership counts at cycle {cycle}")
        previous_created = created
    if retained:
        failures = re.findall(r"^OWNERSHIP-FAIL cycle=(\d+) kind=pool reason=Retained\((\d+)\)$", text, re.MULTILINE)
        if status == 0 or [(int(c), int(n)) for c, n in failures] != [(c, c) for c in expected_cycles]:
            raise InvalidReceipt("planted retention did not fail for the expected 1..N survivors")
        if "cycle-scoped ownership criterion failed" not in text:
            raise InvalidReceipt("negative process failed for a different reason")
    elif status != 0 or f"OWNERSHIP-PASS cycles={cycles} " not in text or "OWNERSHIP-FAIL" in text:
        raise InvalidReceipt(f"ownership gate failed (exit {status})")
    return samples


def run_probe(out: Path, policy: str, cycles: int, retained: bool = False) -> tuple[Sample, ...]:
    contaminated = [key for key in os.environ if key.startswith(("MALLOC_", "GLIBC_TUNABLES", "LD_PRELOAD", "GST_TRACERS", "CERASTREAM_ALLOCATOR_", "CERASTREAM_TEST_"))]
    if contaminated:
        raise InvalidReceipt(f"refuse ambient measurement overrides: {contaminated}")
    env = os.environ | {"CERASTREAM_ALLOCATOR_POLICY": policy, "CERASTREAM_TEST_CYCLES": str(cycles)}
    if retained:
        env["CERASTREAM_TEST_RETAIN"] = "pool"
    with out.open("x") as log:
        result = subprocess.run(COMMAND, cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT, timeout=600, check=False)
    out.with_suffix(".exit").write_text(f"{result.returncode}\n")
    text = out.read_text()
    try:
        return validate(text, result.returncode, cycles, retained)
    except InvalidReceipt:
        print(f"{out.name} (exit {result.returncode}):\n{text}", file=sys.stderr)
        raise


def main() -> int:
    if len(sys.argv) != 3 or sys.argv[1] not in {"check", "measure"}:
        print(__doc__, file=sys.stderr)
        return 2
    mode, directory = sys.argv[1:]
    out = Path(directory)
    out.mkdir(parents=True, exist_ok=True)
    match mode:
        case "check":
            run_probe(out / "clean.log", "system", 20)
            run_probe(out / "retained.log", "system", 3, retained=True)
            run_probe(out / "trim.log", "trim", 20)
            command = tuple("engine::memory_cycles::ownership::allocator_retention_control" if word == TEST else word for word in COMMAND)
            with (out / "allocator-control.log").open("x") as log:
                result = subprocess.run(command, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT, timeout=120, check=False)
            if result.returncode != 0 or "ALLOCATOR-CONTROL retained=1,2,3 created=3 freed=3" not in (out / "allocator-control.log").read_text():
                print((out / "allocator-control.log").read_text(), file=sys.stderr)
                raise InvalidReceipt("native allocator retention control failed")
            print("PASS: 20-cycle ownership; planted retention rejected at 1/2/3; product stop trim exercised")
        case "measure":
            orders = (POLICIES, tuple(reversed(POLICIES)), POLICIES[2:] + POLICIES[:2])
            with (out / "summary.csv").open("x", newline="") as summary:
                writer = csv.writer(summary)
                writer.writerow(("repeat", "policy", "cycles", "slope_kib_per_cycle", "first_kib", "last_kib", "max_kib", "median_cycle_us"))
                for repeat, order in enumerate(orders, 1):
                    for policy in order:
                        samples = run_probe(out / f"{repeat}-{policy}.log", policy, 320)
                        for window in (20, 320):
                            selected = samples[:window]
                            rss = [sample.rss_kib for sample in selected]
                            slope = statistics.linear_regression(range(1, window + 1), rss).slope
                            writer.writerow((repeat, policy, window, f"{slope:.6f}", rss[0], rss[-1], max(rss), statistics.median(sample.elapsed_us for sample in selected)))
                        summary.flush()
                        print(f"measured repeat={repeat} policy={policy} cycles=320", flush=True)
        case _:
            raise InvalidReceipt("unreachable CLI mode")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (InvalidReceipt, OSError, subprocess.TimeoutExpired) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1) from error
