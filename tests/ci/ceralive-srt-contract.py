"""Offline checks for the device SRT job. No package installation or sockets."""

import contextlib
import io
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "ci"))
import ceralive_srt as gate


DECODER_CASES = [
    "engine::srt_ingest_standby_tests::first_returning_frame_has_the_new_colour_before_switch_selection",
    "engine::srt_ingest_standby_tests::picture_shape_survives_a_portrait_publisher_return",
    "engine::srt_ingest_standby_tests::same_colour_portrait_return_never_changes_encoder_format",
]


FAKE_GDB = """#!/usr/bin/python3
import os, select, signal, sys
from pathlib import Path

signal.alarm(4)
mode = os.environ["MODE"]
runner = os.getppid()
read, write = os.pipe()
pid = os.fork()
if pid == 0:
    os.close(read)
    os.setsid()
    if mode != "pipe":
        os.close(1)
    signal.alarm(3)
    os.write(write, b"R")
    if mode != "finite":
        select.select([], [], [], 2)
    os._exit(0)
os.close(write)
assert os.read(read, 1) == b"R"
with open("visits", "a") as log:
    print(os.getpid(), pid, file=log)
Path("ready").touch()
if mode in ("SIGINT", "SIGTERM", "SIGHUP"):
    os.kill(runner, getattr(signal, mode))
if mode not in ("orphan", "pipe"):
    os.waitpid(pid, 0)
report = next(s.removeprefix("set logging file ") for s in sys.argv if s.startswith("set logging file "))
Path(report).write_text(f"* 1 process {pid} (native)\\nreader-exit 0\\n")
"""


class DeviceSrt(unittest.TestCase):
    def test_decoder_and_switch_caps_require_parent_evidence(self) -> None:
        prefix = "0:00:00.123456789 42 0xabc DEBUG "
        factory = (
            prefix
            + "GST_ELEMENT_FACTORY gstelementfactory.c:523:gst_element_factory_create_with_properties: "
            'created element "avdec_h264"\n'
        )
        video = prefix + "videodecoder gstvideodecoder.c:4474:gst_video_decoder_negotiate_"
        raw = "video/x-raw, format=(string)I420, width=(int)320, height=(int)180"
        raw += ", colorimetry=(string)bt601, chroma-site=(string)jpeg"
        setting = f"{video}default:<avdec_h264-0> setting caps {raw}\n"
        allocation = f"{video}pool:<avdec_h264-0> do query ALLOCATION\n"
        scaled = raw.replace("320", "1280").replace("180", "720")
        scaled += ", multiview-mode=(string)mono, multiview-flags=(GstVideoMultiviewFlagsSet)0:ffffffff:/left"
        escaped = "".join("\\" + c if c in ", =()" else c for c in scaled)
        event = (
            prefix + "GST_EVENT gstpad.c:5960:gst_pad_send_event_unchecked:<video_switch:sink_2> "
            f'have event type caps event: 0xabc, time 99:99:99.999999999, seq-num 1, GstEventCaps, caps=(caps)"{escaped}";\n'
        )
        current = prefix + "GST_CAPS gstpad.c:2778:gst_pad_get_current_caps:"
        output = f"{current}<video_switch:src> get current pad caps {scaled}\n"

        def observe(text: str) -> list[str]:
            with contextlib.redirect_stderr(io.StringIO()) as log:
                gate.srt_decoder.report(text.encode(), 42)
            return log.getvalue().splitlines()

        trace = factory + setting + event + allocation + output
        base = "framerate=absent pixel-aspect-ratio=absent interlace-mode=absent colorimetry=bt601 chroma-site=jpeg"
        switch = f"format=I420 width=1280 height=720 {base} multiview-mode=mono multiview-flags=0:ffffffff"
        self.assertEqual(
            observe(trace + output),
            [
                f"srt-video video_switch:sink_2 event {switch}",
                "srt-video factory=avdec_h264 avdec_h264-0:src negotiated format=I420 width=320 height=180 "
                f"{base} multiview-mode=absent multiview-flags=absent",
                f"srt-video video_switch:src current {switch}",
            ],
        )
        for bad in (
            factory + setting,
            factory.replace("created", "creating") + setting + allocation,
            factory + setting + allocation.replace("264-0", "264-1"),
            trace.replace(" 42 ", " 420 "),
            output.replace("video_switch", "another_switch"),
            output.replace("gst_pad_get_current_caps", "gst_pad_query_caps"),
            output.replace("I420", "srt://secret"),
            output.replace("1280", "1, width=(int)2"),
            output[:-1],
            event.replace("sink_2", "src"),
            "\x1b[31m" + output,
            output.rstrip() + "x" * 4096 + "\n",
        ):
            with self.subTest(bad=bad[:80]):
                self.assertEqual(observe(bad), ["srt-video no matching caps observed"])
        private = output.replace("bt601", "https://secret").replace("/left", "/secret")
        private = private.rstrip() + ", token=(string)secret, uri=(string)srt://private\n"
        self.assertEqual(
            observe(private), [f"srt-video video_switch:src current {switch.replace('bt601', 'unknown')}"]
        )
        with mock.patch.object(gate.srt_decoder, "LIMIT", len(output) - 1):
            self.assertEqual(
                observe(output),
                ["srt-video no matching caps observed", "srt-video observation limit reached"],
            )
        many = observe("".join(output.replace("1280", str(i)) for i in range(1, 30)))
        self.assertEqual(len(many), 17)
        self.assertEqual(many[-1], "srt-video observation limit reached")

    def test_decoder_trace_is_exact_private_and_preserves_the_first_result(self) -> None:
        name = "engine::srt_ingest_standby_tests::first_returning_frame_has_the_new_colour_before_switch_selection"
        runtime = gate.Runtime(Path("/unused/libsrt.so"), "unused")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = root / "fixture.py"
            script.write_text(
                """import os, sys
from pathlib import Path
with open("visits", "a") as visits:
    print(sys.argv[-1], file=visits)
if "GST_DEBUG" in os.environ:
    assert "GST_DEBUG_FILE" not in os.environ
    assert os.environ["GST_DEBUG_NO_COLOR"] == "1"
    assert "GST_CAPS:5" in os.environ["GST_DEBUG"]
    prefix = f"0:00:00.123456789 {os.getpid()} 0xabc DEBUG "
    print("srt://private/?token=secret", file=sys.stderr)
    print(prefix + 'GST_ELEMENT_FACTORY gstelementfactory.c:523:gst_element_factory_create_with_properties: created element "avdec_h264"', file=sys.stderr)
    print(prefix + 'GST_CAPS gstpad.c:2778:gst_pad_get_current_caps:<avdec_h264-0:src> get current pad caps video/x-raw, format=(string)I420, width=(int)320, height=(int)180', file=sys.stderr)
    print("x" * 200000, file=sys.stderr)
print("libtest output")
sys.exit(int(sys.argv[1]))
"""
            )
            with mock.patch.dict(os.environ, {"GST_DEBUG_FILE": str(root / "raw")}):
                os.environ.pop("GST_DEBUG", None)
                for case, code in ((name, 101), (name, 0), (name + "_other", 0)):
                    with self.subTest(case=case, code=code), contextlib.redirect_stderr(io.StringIO()) as log:
                        args = [sys.executable, str(script), str(code), "--include-ignored", "--exact", case]
                        command = gate.Command(args, root, required=False)
                        if code:
                            with self.assertRaisesRegex(gate.Failure, "exited 101, expected 0"):
                                gate.traced(command, runtime)
                        else:
                            self.assertEqual(gate.traced(command, runtime), "libtest output\n")
                        if case == name:
                            self.assertIn("factory=avdec_h264", log.getvalue())
                        else:
                            self.assertEqual(log.getvalue(), "")
                        self.assertNotIn("secret", log.getvalue())
                        self.assertNotIn("srt://", log.getvalue())
                        self.assertLess(len(log.getvalue()), 1024)
                with contextlib.redirect_stderr(io.StringIO()) as log:
                    args = [sys.executable, str(script), "0", "--include-ignored", "--exact", name]
                    with mock.patch.object(gate.srt_decoder, "LIMIT", 1024):
                        with self.assertRaisesRegex(gate.Failure, "expected one loaded libsrt"):
                            gate.traced(gate.Command(args, root), runtime)
                    self.assertIn("srt-video observation limit reached", log.getvalue())
            self.assertEqual((root / "visits").read_text().splitlines(), [name, name, name + "_other", name])
            self.assertFalse((root / "raw").exists())

    def test_debugger_deadline_and_interrupt_reap_both_processes(self) -> None:
        handlers = {sig: signal.getsignal(sig) for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
        for mode, reason in (
            ("timeout", "deadline"),
            ("pipe", "deadline"),
            ("SIGINT", "interrupted"),
            ("SIGTERM", "interrupted"),
            ("SIGHUP", "interrupted"),
            ("orphan", "left.*child"),
        ):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                debugger = root / "gdb"
                debugger.write_text(FAKE_GDB)
                debugger.chmod(0o700)
                visits = root / "visits"
                env = dict(
                    os.environ,
                    MODE=mode,
                    PATH=directory,
                    LD_DEBUG="libs",
                    LD_DEBUG_OUTPUT=str(root / "loader"),
                )

                def clock() -> float:
                    # Advance only after both processes exist, without waiting out a real deadline.
                    expired = mode in ("timeout", "pipe") and (root / "ready").exists()
                    return time.monotonic() + (181 if expired else 0)

                with mock.patch.object(gate.srt_reader, "monotonic", clock):
                    with self.assertRaisesRegex(RuntimeError, reason):
                        gate.srt_reader.observe(["fixture"], root, env)
                debugger_pid, inferior_pid = visits.read_text().split()
                for pid in (debugger_pid, inferior_pid):
                    self.assertFalse(Path("/proc", pid).exists(), f"{mode}: unreaped PID {pid}")
                for sig, previous in handlers.items():
                    self.assertEqual(signal.getsignal(sig), previous)

    def test_debugger_refuses_shared_child_custody(self) -> None:
        # A separate bounded child belongs to this test, not the debugger.
        script = "import select; select.select([0], [], [], 3)"
        with subprocess.Popen([sys.executable, "-c", script], stdin=subprocess.PIPE) as other:
            with self.assertRaisesRegex(RuntimeError, "exclusive child ownership"):
                gate.srt_reader.run_debugger(["/usr/bin/true"], Path.cwd(), {})
            self.assertIsNone(other.poll())
            other.communicate(timeout=2)
            self.assertEqual(other.returncode, 0)

    def test_fault_offset_is_reported_without_paths_arguments_or_locals(self) -> None:
        report = (
            "reader-pc 0x4234\n"
            "  0x4000 0x5000 0x1000 0x2000 r-xp /private/path/libgstsrt.so\n"
            "#0  0x00004234 in ?? (token=secret) from /private/path/libgstsrt.so\n"
            "private_local = sensitive\n"
        )
        diagnostics = io.StringIO()
        with contextlib.redirect_stderr(diagnostics):
            gate.srt_reader.frames(report)
        self.assertEqual(
            diagnostics.getvalue().splitlines(),
            ["fault-pc=libgstsrt.so+0x2234", "thread=fault frame=0 libgstsrt.so+0x2234 ??"],
        )

    def test_reader_diagnostic_observes_first_execution_and_preserves_status(self) -> None:
        name = "engine::srt_ingest_retry_tests::held_reader_does_not_dial_until_released"
        runtime = gate.Runtime(Path("/unused/libsrt.so"), "unused")
        with tempfile.TemporaryDirectory() as directory:
            visits = Path(directory) / "visits"

            def invoke(action: str, *, required: bool = False) -> str:
                script = f'echo "$$" >> visits; echo child; {action}'
                (Path(directory) / "fixture.sh").write_text(script)
                args = ["/bin/sh", "./fixture.sh", "--include-ignored", "--exact", name]
                return gate.traced(gate.Command(args, Path(directory), required), runtime)

            diagnostics = io.StringIO()
            with contextlib.redirect_stderr(diagnostics):
                self.assertEqual(invoke("exit 0"), "child\n")
                self.assertIn(f"inferior={visits.read_text().strip()}", diagnostics.getvalue())
                with self.assertRaisesRegex(gate.Failure, "exited 7"):
                    invoke("exit 7")
                with self.assertRaisesRegex(gate.Failure, "exited -15"):
                    invoke("kill -TERM $$")
                with self.assertRaisesRegex(gate.Failure, "expected one loaded libsrt"):
                    invoke("exit 0", required=True)
            self.assertIn("signal=15", diagnostics.getvalue())
            self.assertIn("frame=0", diagnostics.getvalue())
            self.assertEqual(len(visits.read_text().splitlines()), 4)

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
            "engine::srt_ingest_retry_tests::held_reader_does_not_dial_until_released",
            "engine::srt_ingest_retry_tests::refused_reader_waits_before_every_redial",
            "engine::srt_ingest_standby_tests::a_publisher_that_leaves_is_covered_by_black_and_comes_back",
            "engine::srt_ingest_standby_tests::return_output::decoded_sound_and_picture_return_together",
            "engine::srt_ingest_standby_tests::stop_tail::stop_ends_the_picture_and_the_sound_in_time",
            *DECODER_CASES,
        ]
        self.assertEqual(gate.select("cerastream", cases), cases)
        for case in cases:
            with self.assertRaises(gate.Failure):
                gate.select("cerastream", [name for name in cases if name != case])
        for case in DECODER_CASES:
            with self.assertRaises(gate.Failure):
                gate.select("cerastream", [name if name != case else name + "_other" for name in cases])
            with self.assertRaises(gate.Failure):
                gate.select("cerastream", [*cases, case])

    def test_dual_decoder_roster_and_failures(self) -> None:
        first, hd, sd = DECODER_CASES
        other = first + "_other"
        engine = [*gate.ENGINE_CASES, other]
        engine.insert(engine.index(hd), sd + "_other")
        transport = "tests::in_process_loopback_send_and_stats_are_live"
        inventory = {"cerastream": engine, "cerastream-transport": [transport]}
        runs = []

        def binaries(package):
            return {"cerastream" if package == "cerastream" else "cerastream_transport": Path(package)}

        def execute(command, runtime):
            binary, *args = command.args
            if binary == "gst-inspect-1.0":
                return ""
            if args == ["--list"]:
                self.assertFalse(runs)
                names = inventory[binary]
                return "".join(f"{name}: test\n" for name in names) + f"\n{len(names)} tests, 0 benchmarks\n"
            flags = ["--include-ignored", "--exact"]
            if args[-1] == sd and command.decoder == "avdec_h264":
                flags.insert(0, "--no-capture")
            self.assertEqual(args[:-1], flags)
            self.assertTrue(command.required)
            name = args[-1]
            runs.append((name, command.decoder))
            if runs[-1] == failure:
                if malformed:
                    return "running 0 tests\n"
                raise gate.Failure("reader factory mismatch")
            return (
                f"running 1 test\ntest {name} ... ok\n"
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            )

        expected = [(transport, None)]
        natural = [*engine[: engine.index(first)], sd, first, sd + "_other", hd, other]
        expected.extend((name, "avdec_h264" if name in DECODER_CASES else None) for name in natural)
        expected.extend((name, "openh264dec") for name in DECODER_CASES)
        with (
            mock.patch.object(gate, "probe"),
            mock.patch.object(gate, "binaries", binaries),
            mock.patch.object(gate, "traced", execute),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            failure = None
            gate.run(Path("unused"))
            self.assertEqual(runs, expected)
            for failure in ((sd, "avdec_h264"), (hd, "avdec_h264"), (hd, "openh264dec")):
                for malformed in (False, True):
                    runs.clear()
                    reason = "expected one completed test" if malformed else "reader factory mismatch"
                    with (
                        self.subTest(failure=failure, malformed=malformed),
                        self.assertRaisesRegex(gate.Failure, reason),
                    ):
                        gate.run(Path("unused"))
                    self.assertEqual(runs, expected[: expected.index(failure) + 1])

    def test_sd_receipts_do_not_replace_a_completed_test(self) -> None:
        name = DECODER_CASES[2]
        runtime = gate.Runtime(Path("/unused/libsrt.so"), "unused")
        wide = (
            'SRT Wide Decoded { unit: "cerastreamsrtunit0", stream: Seqnum(316), factory: "avdec_h264", '
            'caps: Caps(video/x-raw(memory:SystemMemory) { format: (gchararray) "I420", '
            'width: (gint) 320, height: (gint) 180, interlace-mode: (gchararray) "progressive", '
            'pixel-aspect-ratio: (GstFraction) 1/1, chroma-site: (gchararray) "jpeg", '
            'colorimetry: (gchararray) "bt601", framerate: (GstFraction) 30/1 }) }'
        )
        portrait = (
            wide.replace("Wide", "PortraitSd")
            .replace("unit0", "unit1")
            .replace("316", "763")
            .replace("320, height: (gint) 180", "180, height: (gint) 320")
        )
        passed = (
            f"running 1 test\ntest {name} ... ok\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2756 filtered out; finished in 5.00s"
        )
        for status, result in ((0, passed), (101, passed), (0, "running 0 tests")):
            with self.subTest(status=status, result=result), contextlib.redirect_stderr(io.StringIO()) as log:
                script = (
                    "import sys\n"
                    "assert sys.argv[1] == '--no-capture'\n"
                    f"print({wide!r}, file=sys.stderr)\n"
                    "print('srt://private/?token=secret', file=sys.stderr)\n"
                    f"print({portrait!r}, file=sys.stderr)\n"
                    f"print({result!r})\n"
                    f"sys.exit({status})"
                )
                args = [sys.executable, "-c", script, "--no-capture", "--include-ignored", "--exact", name]
                command = gate.Command(args, required=False, decoder="avdec_h264")
                if status:
                    with self.assertRaisesRegex(gate.Failure, "exited 101, expected 0"):
                        gate.traced(command, runtime)
                else:
                    output = gate.traced(command, runtime)
                    self.assertEqual(output, result + "\n")
                    if result == passed:
                        gate.verify_result(output, name)
                    else:
                        with self.assertRaisesRegex(gate.Failure, "expected one completed test"):
                            gate.verify_result(output, name)
                self.assertEqual(log.getvalue().splitlines()[:2], [wide, portrait])
                self.assertNotIn("secret", log.getvalue())
        for records in (
            [wide],
            [portrait, wide],
            [wide, portrait, portrait],
            [wide, portrait.replace("jpeg", "srt://secret")],
            [wide, portrait + "x" * 1024],
        ):
            with contextlib.redirect_stderr(io.StringIO()) as log:
                self.assertFalse(gate.report_sd("\n".join(records) + "\n"))
                self.assertNotIn("secret", log.getvalue())
                self.assertLessEqual(len(log.getvalue().splitlines()), 2)

        pair = f"{wide}\n{portrait}\n"
        for tail in ("SRT Wid", "SRT Portr"):
            script = f"import sys; sys.stderr.write({(pair + tail)!r}); print({passed!r})"
            args = [sys.executable, "-c", script, "--no-capture", "--include-ignored", "--exact", name]
            command = gate.Command(args, required=False, decoder="avdec_h264")
            with self.subTest(tail=tail), contextlib.redirect_stderr(io.StringIO()) as log:
                with self.assertRaisesRegex(gate.Failure, "missing or ambiguous SD reader receipts"):
                    gate.verify_result(gate.traced(command, runtime), name)
                self.assertEqual(log.getvalue(), pair)

        for record in (wide, portrait):
            for cut in range(len("SRT "), len(record) + 1):
                with (
                    self.subTest(cut=cut, feed=record[:14]),
                    contextlib.redirect_stderr(io.StringIO()) as log,
                ):
                    self.assertFalse(gate.report_sd(pair + record[:cut]))
                    self.assertEqual(log.getvalue(), pair)
        for noise in ("SRT Warning: secret", "SRT Port unavailable\n", "unrelated SRT Wid"):
            with self.subTest(noise=noise), contextlib.redirect_stderr(io.StringIO()) as log:
                self.assertTrue(gate.report_sd(pair + noise))
                self.assertEqual(log.getvalue(), pair)
        width = "width: (gint) 180, "
        for bad in (
            f"{wide}\nSRT Portr\n{portrait}\n",
            pair[:-1],
            pair.replace(width, ""),
            pair.replace(width, width * 2),
            pair.replace("unit1", "unit0"),
            pair.replace("763", "316"),
            pair.replace("763", "0"),
            wide + "\n" + portrait.replace("jpeg", "mpeg2") + "\n",
            pair.replace("30/1", "30/0"),
            pair.replace("bt601", "bt709"),
            pair.replace(width, "width: (gint) 320, "),
            pair.replace("avdec_h264", "openh264dec"),
            pair + "SRT PortraitSd Decoded { secret",
            f"{wide}\nsecret {portrait}\n{portrait}\n",
            f"{wide}\nSRT PortraitHd Decoded {{ secret }}\n{portrait}\n",
            f"{wide}\nsecret\r{portrait}\n",
            pair + pair,
            pair + "thread 'other' panicked at secret\n",
        ):
            with self.subTest(bad=bad[-60:]), contextlib.redirect_stderr(io.StringIO()) as log:
                self.assertFalse(gate.report_sd(bad))
                self.assertNotIn("secret", log.getvalue())

    def test_sd_failure_reports_only_the_matching_panic_and_caps_difference(self) -> None:
        name = DECODER_CASES[2]
        source = "crates/cerastream/src/engine/tests/srt_ingest_standby.rs:795:21"
        panic = f"thread '{name}' (42) panicked at {source}:"
        caps = (
            'Caps(video/x-raw(memory:SystemMemory) { format: (gchararray) "I420", '
            'width: (gint) 640, height: (gint) 480, interlace-mode: (gchararray) "progressive", '
            'pixel-aspect-ratio: (GstFraction) 1/1, chroma-site: (gchararray) "jpeg", '
            'colorimetry: (gchararray) "bt601", framerate: (GstFraction) 30/1 })'
        )
        other = caps.replace("bt601", "bt709")
        noise = "srt://secret\n" + panic.replace(name, name + "_other") + "\n"
        for details, expected in (
            (
                f"assertion `left == right` failed\n  left: {other}\n right: {caps}\n",
                ["SD caps left/right colorimetry=bt709/bt601"],
            ),
            (f"encoder changed format: [{other}, {caps}]\n", ["SD caps event 1 colorimetry=bt709/bt601"]),
            ("assertion `left == right` failed\n  left: secret\n right: secret\n", []),
            (f"secret\n  left: {other}\n right: {caps}\n", []),
        ):
            text = noise + panic + "\n" + details + noise * 100
            script = f"import sys; print('secret'); print({text!r}, file=sys.stderr); sys.exit(101)"
            args = [sys.executable, "-c", script, "--no-capture", "--include-ignored", "--exact", name]
            command = gate.Command(args, required=False, decoder="avdec_h264")
            with self.subTest(details=details), contextlib.redirect_stderr(io.StringIO()) as log:
                with self.assertRaisesRegex(gate.Failure, "exited 101, expected 0") as failure:
                    gate.traced(command, gate.Runtime(Path(), ""))
                self.assertEqual(log.getvalue().splitlines(), [f"SD panic {source}", *expected])
                self.assertNotIn("secret", str(failure.exception))

    def test_decoder_environment_is_per_process(self) -> None:
        key = "CERASTREAM_TEST_EXPECT_H264_DECODER"
        rank = "GST_PLUGIN_FEATURE_RANK"
        script = f"import os; print(os.getenv('{key}'), os.getenv('{rank}'))"
        runtime = gate.Runtime(Path("/unused/libsrt.so"), "unused")
        with mock.patch.dict(os.environ, {key: "stale", rank: "stale"}):
            for decoder, expected in (
                ("avdec_h264", "avdec_h264 None\n"),
                ("openh264dec", "openh264dec avdec_h264:0\n"),
                (None, "None stale\n"),
                ("avdec_h264", "avdec_h264 None\n"),
            ):
                name = DECODER_CASES[1] if decoder else DECODER_CASES[1] + "_other"
                args = [sys.executable, "-c", script, "--include-ignored", "--exact", name]
                command = gate.Command(args, required=False, decoder=decoder)
                self.assertEqual(gate.traced(command, runtime), expected)
                self.assertEqual((os.environ[key], os.environ[rank]), ("stale", "stale"))
            name = DECODER_CASES[1]
            with self.assertRaisesRegex(gate.Failure, "unknown H.264 decoder"):
                gate.traced(gate.Command(["unused", "--exact", name], decoder="other"), runtime)
            for tail in (["--list"], ["--exact", name + "_other"], ["--skip", name]):
                with self.assertRaisesRegex(gate.Failure, "outside the three SRT cases"):
                    gate.traced(gate.Command(["unused", *tail], decoder="openh264dec"), runtime)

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
