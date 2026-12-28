"""Offline checks for the device SRT job. No package installation or sockets."""

import sys
import tempfile
import unittest
from pathlib import Path

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "ci"))
import ceralive_srt as gate


class DeviceSrt(unittest.TestCase):
    def test_version_requires_success_and_matching_build_and_runtime(self) -> None:
        version = "1.5.7"
        report = (
            "Built with SRT Library version: 1.5.7\n"
            "SRT Library version: 1.5.7, clock type: GETTIME_MONOTONIC\n"
        )
        gate.verify_version(report, version)
        for bad in (
            "",
            report.splitlines()[0],
            report.replace(version, "1.5.5", 1),
            report.replace("1.5.7,", "1.5.70,"),
            report + report,
        ):
            with self.assertRaises(gate.Failure):
                gate.verify_version(bad, version)
        runtime = gate.Runtime(Path("/unused/libsrt.so"), "unused")
        for status in (0, 2):
            command = gate.Command(["/bin/sh", "-c", f"exit {status}"], required=False)
            if status:
                with self.assertRaisesRegex(gate.Failure, "exited 2"):
                    gate.traced(command, runtime)
            else:
                self.assertEqual(gate.traced(command, runtime), "")

    def test_required_job_installs_before_running(self) -> None:
        jobs = yaml.safe_load((gate.ROOT / ".github/workflows/ci.yml").read_text())["jobs"]
        self.assertIn("ceralive-srt", jobs["ci-summary"]["needs"])
        job = jobs["ceralive-srt"]
        self.assertEqual(job["if"], jobs["rust"]["if"])
        commands = [s["run"].strip() for s in job["steps"] if "run" in s]
        install = commands.index("ci/cross/install-ceralive-srt.sh amd64")
        self.assertLess(commands.index("bash tests/ci/srt-installer-entrypoint.sh"), install)
        self.assertLess(install, commands.index('python3 ci/ceralive_srt.py "$RUNNER_TEMP/srt.deb"'))
        for conflict in ("srt-tools", "libsrt-gnutls-dev"):
            self.assertNotIn(conflict, "\n".join(commands))

    def test_loader_uses_initialized_objects_not_search_candidates(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            lib = Path(directory) / "libsrt.so.1.5"
            lib.write_bytes(b"one")
            expected = gate.Runtime(lib, gate.digest(lib))
            init = f"  42:\tcalling init: {lib}\n"
            search = "  42:\t trying file=/wrong/libsrt.so.1.5\n"
            gate.verify_loads(search + init, expected, True)
            for trace in (search, init + init, init + "  42:\tcalling init: /wrong/libsrt-gnutls.so.1.5\n"):
                with self.assertRaises(gate.Failure):
                    gate.verify_loads(trace, expected, True)
            lib.write_bytes(b"replaced")
            with self.assertRaises(gate.Failure):
                gate.verify_loads(init, expected, True)

    def test_missing_and_empty_targets_fail(self) -> None:
        for target in ("cerastream_transport", "loopback", "reconnect", "cerastream"):
            with self.assertRaises(gate.Failure):
                gate.select(target, [])
        with self.assertRaises(gate.Failure):
            gate.select("loopback", ["another_test"])
        cases = [
            "engine::srt_ingest_retry_tests::refused_reader_waits_before_every_redial",
            "engine::srt_ingest_standby_tests::a_publisher_that_leaves_is_covered_by_black_and_comes_back",
            "engine::srt_ingest_standby_tests::return_output::decoded_sound_and_picture_return_together",
            "engine::srt_ingest_standby_tests::stop_tail::stop_ends_the_picture_and_the_sound_in_time",
        ]
        self.assertEqual(gate.select("cerastream", cases), cases)
        for case in cases:
            with self.assertRaises(gate.Failure):
                gate.select("cerastream", [name for name in cases if name != case])

    def test_discovery_rejects_partial_output(self) -> None:
        self.assertEqual(gate.discover("example: test\n\n1 test, 0 benchmarks\n"), ["example"])
        for listing in ("example: test\n", "example: test\n\n2 tests, 0 benchmarks"):
            with self.assertRaises(gate.Failure):
                gate.discover(listing)

    def test_success_without_receiver_or_publishers_is_not_transfer_proof(self) -> None:
        expected = gate.Runtime(Path("/unused/libsrt.so"), "unused")
        for case, missing in (
            ("srt_live_transmit_60s_ffprobe_clean_and_cadence", "receiver"),
            (
                "engine::srt_ingest_standby_tests::a_publisher_that_leaves_is_covered_by_black_and_comes_back",
                "publisher",
            ),
        ):
            command = gate.Command(["/usr/bin/true", case], required=False)
            with self.assertRaisesRegex(gate.Failure, missing):
                gate.traced(command, expected)

    def test_long_running_notice_is_not_a_result(self) -> None:
        name = "srt_live_transmit_60s_ffprobe_clean_and_cadence"
        start = "running 1 test\n"
        notice = f"test {name} has been running for over 60 seconds\n"
        success = f"test {name} ... ok\n"
        summary = (
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 63.12s"
        )
        passed = start + notice + success + summary
        gate.verify_result(passed, name)
        gate.verify_result(f"{start}{passed}\n{success}{summary}", name)
        gate.verify_result(f"{start}test {name} ... \n{passed}\nok\n{summary}", name)
        for bad in (
            notice + start + success + summary,
            start + success + notice + summary,
            passed + "\n" + notice,
            start + notice + notice + success + summary,
            start + notice.replace(name, name + "_other") + success + summary,
            start + notice.replace("60 seconds", "60 seconds FAILED") + success + summary,
            start + notice,
            start + notice + summary,
            passed.replace("... ok", "... FAILED"),
            passed.replace("1 passed", "0 passed"),
            passed.replace("0 ignored", "1 ignored"),
        ):
            with self.subTest(output=bad), self.assertRaises(gate.Failure):
                gate.verify_result(bad, name)

    def test_only_a_completed_nonempty_run_counts(self) -> None:
        summary = (
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.01s"
        )
        passed = f"\nrunning 1 test\ntest intended ... ok\n\n{summary}\n"
        gate.verify_result(passed, "intended")
        gate.verify_result(f"running 1 test\n{passed}\ntest intended ... ok\n{summary}", "intended")
        gate.verify_result(f"running 1 test\ntest intended ... \n{passed}\nok\n{summary}", "intended")
        for bad in (
            "",
            "running 1 test",
            summary,
            "running 0 tests\n" + passed,
            "test unrelated ... ok\n" + passed,
            "test intended ... FAILED\n" + passed,
            passed.replace("intended", "unrelated"),
            passed.replace("... ok", "... FAILED"),
            passed + passed,
            "running 1 test\n" + passed,
            passed.replace("1 passed", "0 passed") + passed,
            passed + "\ninterrupted",
            passed.replace("1 passed", "0 passed"),
            passed.replace("0 ignored", "1 ignored"),
            passed.replace("0 failed", "1 failed"),
        ):
            with self.assertRaises(gate.Failure):
                gate.verify_result(bad, "intended")


if __name__ == "__main__":
    unittest.main()
