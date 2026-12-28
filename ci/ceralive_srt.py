"""Run the default transport and SRT engine tests against the pinned Debian runtime."""

import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

import srt_decoder
import srt_reader

ROOT = Path(__file__).resolve().parents[1]
LIB = Path("usr/lib/x86_64-linux-gnu")
RETRY = "engine::srt_ingest_retry_tests::"
HELD_READER = RETRY + "held_reader_does_not_dial_until_released"
STANDBY = "engine::srt_ingest_standby_tests::"
FIRST_COLOUR = STANDBY + "first_returning_frame_has_the_new_colour_before_switch_selection"
SD_PORTRAIT = STANDBY + "same_colour_portrait_return_never_changes_encoder_format"
DECODER_CASES = (
    FIRST_COLOUR,
    STANDBY + "picture_shape_survives_a_portrait_publisher_return",
    SD_PORTRAIT,
)
PUBLISHER_RETURN = STANDBY + "a_publisher_that_leaves_is_covered_by_black_and_comes_back"
ENGINE_CASES = (
    HELD_READER,
    RETRY + "refused_reader_waits_before_every_redial",
    PUBLISHER_RETURN,
    STANDBY + "return_output::decoded_sound_and_picture_return_together",
    STANDBY + "stop_tail::stop_ends_the_picture_and_the_sound_in_time",
    *DECODER_CASES,
)
LOOPBACK = "srt_live_transmit_60s_ffprobe_clean_and_cadence"


class Failure(RuntimeError):
    """The run did not establish library identity or test coverage."""


@dataclass(frozen=True)
class Runtime:
    path: Path
    sha256: str


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def reference(deb: Path) -> tuple[Runtime, str]:
    # The installer removes its download. Check an independent copy against the
    # same pin rather than trusting the version or hashing the host as its own oracle.
    pin = ROOT / "ci/cross/ceralive-srt.env"
    values = dict(line.split("=", 1) for line in pin.read_text().splitlines())
    if digest(deb) != values["CERALIVE_SRT_SHA256_AMD64"]:
        raise Failure("reference package checksum mismatch")
    with tempfile.TemporaryDirectory() as directory:
        subprocess.run(["dpkg-deb", "-x", deb, directory], check=True)
        runtime = (Path(directory) / LIB / "libsrt.so.1.5").resolve(strict=True)
        expected = Runtime(Path("/") / runtime.relative_to(directory), digest(runtime))
        return expected, values["CERALIVE_SRT_VERSION"].partition("+")[0]


def verify_loads(trace: str, expected: Runtime, required: bool) -> bool:
    # glibc reports many search candidates. Only initialization records prove
    # a load, including dlopen of GStreamer's SRT plugin after process startup.
    paths = re.findall(r"^\s*\d+:\s+calling init: (.+)$", trace, re.MULTILINE)
    loaded = [Path(p) for p in paths if re.match(r"libsrt(?:-[^.]+)?\.so(?:\.|$)", Path(p).name)]
    if not loaded and not required:
        return False
    if len(loaded) != 1:
        raise Failure(f"expected one loaded libsrt, got {loaded}")
    actual = Runtime(loaded[0].resolve(strict=True), digest(loaded[0]))
    if actual != expected:
        raise Failure(f"wrong libsrt: loaded {actual}, expected {expected}")
    return True


@dataclass(frozen=True)
class Command:
    args: list[str]
    cwd: Path = ROOT
    required: bool = True
    merge_stderr: bool = False
    decoder: str | None = None


SD_FIELDS = {
    "format": r'\(gchararray\) "(I420|NV12)"',
    "width": r"\(gint\) ([1-9][0-9]{0,4})",
    "height": r"\(gint\) ([1-9][0-9]{0,4})",
    "framerate": r"\(GstFraction\) ([0-9]{1,6}/[1-9][0-9]{0,5})",
    "pixel-aspect-ratio": r"\(GstFraction\) ([0-9]{1,6}/[1-9][0-9]{0,5})",
    "interlace-mode": r'\(gchararray\) "(progressive|interleaved)"',
    "colorimetry": r'\(gchararray\) "(bt601|bt709)"',
    "chroma-site": r'\(gchararray\) "(jpeg|mpeg2|dv|cosited|none)"',
    "multiview-mode": r'\(gchararray\) "(mono|left|right)"',
    "multiview-flags": r"\(GstVideoMultiviewFlagsSet\) (0:ffffffff)(?::[/a-z-]+)?",
}
SD_ENCODER = {
    "format": "I420",
    "width": "640",
    "height": "480",
    "framerate": "30/1",
    "pixel-aspect-ratio": "1/1",
    "interlace-mode": "progressive",
    "colorimetry": "bt601",
    "chroma-site": "jpeg",
}


def sd_caps(text: str) -> dict[str, str] | None:
    """Parse only typed values, never forward flag descriptions or arbitrary keys."""
    caps = re.fullmatch(r"Caps\(video/x-raw\(memory:SystemMemory\) \{ (.+) \}\)", text)
    if not caps:
        return None
    fields = {}
    for part in caps[1].split(", "):
        key, _, value = part.partition(": ")
        if key in fields or key not in SD_FIELDS or not (match := re.fullmatch(SD_FIELDS[key], value)):
            return None
        fields[key] = match[1]
    return fields


def report_sd_failure(stderr: str) -> None:
    panic = re.compile(
        rf"thread '{re.escape(SD_PORTRAIT)}'(?: \([0-9]{{1,10}}\))? panicked at "
        r"(crates/cerastream/src/engine/tests/srt_(?:ingest_standby|decoder)\.rs:[1-9][0-9]{0,5}:[1-9][0-9]{0,3}):"
    )
    lines = (raw[:-1] if len(raw) <= 4096 and raw.endswith("\n") else "" for raw in io.StringIO(stderr))
    for line in lines:
        if not (match := panic.fullmatch(line)):
            continue
        print(f"SD panic {match[1]}", file=sys.stderr)
        message = next(lines, "")
        if message == "assertion `left == right` failed":
            left, right = next(lines, ""), next(lines, "")
            if not left.startswith("  left: ") or not right.startswith(" right: "):
                return
            actual, expected = sd_caps(left[8:]), sd_caps(right[8:])
            if actual and expected:
                report_caps_diff("left/right", actual, expected)
        elif message.startswith("encoder changed format: [Caps(") and message.endswith("]"):
            events = message.removeprefix("encoder changed format: [Caps(")[:-1].split(", Caps(", 2)
            for index, event in enumerate(events[:2], 1):
                if actual := sd_caps("Caps(" + event):
                    report_caps_diff(f"event {index}", actual, SD_ENCODER)
        return


def report_caps_diff(label: str, actual: dict[str, str], expected: dict[str, str]) -> None:
    differences = [
        f"{key}={actual.get(key, 'absent')}/{expected.get(key, 'absent')}"
        for key in SD_FIELDS
        if actual.get(key) != expected.get(key)
    ]
    if differences:
        print(f"SD caps {label}", *differences, file=sys.stderr)


def report_sd(stderr: str) -> bool:
    record = re.compile(
        r'SRT (Wide|PortraitSd) Decoded \{ unit: "cerastreamsrtunit(0|[1-9][0-9]{0,9})", '
        r'stream: Seqnum\(([1-9][0-9]{0,9})\), factory: "avdec_h264", caps: (.+) \}\n'
    )
    expected = iter([("Wide", "320", "180"), ("PortraitSd", "180", "320")])
    units, streams = set(), set()
    for line in io.StringIO(stderr):
        if "panicked at " in line:
            return False
        # A write can stop inside the feed name. Match the whole fragment,
        # not the start of unrelated messages such as "SRT Warning".
        if line.startswith("SRT "):
            fragment = line.rstrip("\r\n")
            if "SRT Wide".startswith(fragment) or "SRT PortraitSd".startswith(fragment):
                return False
        if "SRT Wide" not in line and "SRT Portrait" not in line and "Decoded {" not in line:
            continue
        if len(line) > 1025 or not (match := record.fullmatch(line)):
            return False
        feed, unit, stream, caps = match.groups()
        target = next(expected, None)
        if not target or feed != target[0] or unit in units or stream in streams:
            return False
        if max(int(unit), int(stream)) > 0xFFFFFFFF:
            return False
        if sd_caps(caps) != dict(SD_ENCODER, width=target[1], height=target[2]):
            return False
        units.add(unit)
        streams.add(stream)
        print(line, end="", file=sys.stderr, flush=True)
    return len(units) == 2


def traced(command: Command, runtime: Runtime) -> str:
    """Use fresh, per-PID loader logs, separate from libtest and child output."""
    with tempfile.TemporaryDirectory() as directory:
        prefix = Path(directory) / "loader"
        env = dict(
            os.environ,
            LD_DEBUG="libs",
            LD_DEBUG_OUTPUT=str(prefix),
            CI="true",
            CARGO_MANIFEST_DIR=str(command.cwd),
            LC_ALL="C",
        )
        env.pop("CERASTREAM_TEST_EXPECT_H264_DECODER", None)
        if command.decoder is not None:
            if command.args[-2:-1] != ["--exact"] or command.args[-1] not in DECODER_CASES:
                raise Failure("decoder expectation outside the three SRT cases")
            # Rank selects a candidate. Only the Rust reader assertions prove
            # which decoder supplied the initial and returning pictures.
            env["CERASTREAM_TEST_EXPECT_H264_DECODER"] = command.decoder
            env.pop("GST_PLUGIN_FEATURE_RANK", None)
            if command.decoder == "openh264dec":
                env["GST_PLUGIN_FEATURE_RANK"] = "avdec_h264:0"
            elif command.decoder != "avdec_h264":
                raise Failure("unknown H.264 decoder expectation")
        receipts_ok = True
        sd = command.decoder == "avdec_h264" and command.args[-1] == SD_PORTRAIT
        if command.args[-2:] == ["--exact", HELD_READER]:
            pid, status, output = srt_reader.observe(command.args, command.cwd, env)
        else:
            stderr = subprocess.STDOUT if command.merge_stderr else None
            diagnose = command.args[-2:] == ["--exact", FIRST_COLOUR]
            if diagnose:
                env.pop("GST_DEBUG_FILE", None)
                env.update(GST_DEBUG=srt_decoder.DEBUG, GST_DEBUG_NO_COLOR="1")
                stderr = subprocess.PIPE
            elif sd:
                stderr = subprocess.PIPE
            with subprocess.Popen(
                command.args,
                cwd=command.cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=stderr,
                text=not sd,
            ) as process:
                if diagnose:
                    output = srt_decoder.capture(process)
                else:
                    output, errors = process.communicate()
                    if sd:
                        output = output.decode(errors="replace")
                        stderr_text = errors.decode(errors="replace")
                        receipts_ok = report_sd(stderr_text)
                        if process.returncode:
                            report_sd_failure(stderr_text)
            pid, status = process.pid, process.returncode
        parent = Path(f"{prefix}.{pid}")
        if not parent.is_file():
            raise Failure(f"missing loader trace for {command.args}")
        receiver = False
        publishers = 0
        for log in sorted(Path(directory).glob("loader.*")):
            trace = log.read_text()
            program = re.search(r"initialize program: (.+)", trace)
            executable = Path(program[1]).name if program else ""
            tool = executable == "srt-live-transmit"
            receiver |= tool and log != parent
            engine = re.fullmatch(r"cerastream-[0-9a-f]+", executable)
            if engine and log != parent and executable == Path(command.args[0]).name:
                publishers += 1
            required = (log == parent and command.required) or tool or bool(engine)
            if verify_loads(trace, runtime, required):
                print(f"{log.name} {executable} libsrt={runtime.path} sha256={runtime.sha256}", flush=True)
        if status != 0:
            if sd:
                raise Failure(f"{SD_PORTRAIT} exited {status}, expected 0")
            print(output, file=sys.stderr)
            raise Failure(f"{command.args} exited {status}, expected 0")
        if not receipts_ok:
            raise Failure("missing or ambiguous SD reader receipts")
        if LOOPBACK in command.args and not receiver:
            raise Failure("missing srt-live-transmit receiver trace")
        # Gateway starts the same test executable for the original and returning publisher.
        if PUBLISHER_RETURN in command.args and publishers < 2:
            raise Failure("missing initial or returning publisher trace")
        return output


def discover(listing: str) -> list[str]:
    names = re.findall(r"^(\S+): test$", listing, re.MULTILINE)
    count = re.search(r"(?m)^(\d+) tests?, 0 benchmarks\Z", listing.rstrip())
    if not count or int(count[1]) != len(names):
        raise Failure(f"incomplete libtest inventory: {listing}")
    return names


def select(target: str, names: list[str]) -> list[str]:
    if target == "cerastream":
        names = [name for name in names if name.startswith((RETRY, STANDBY))]
        if missing := set(ENGINE_CASES) - set(names):
            raise Failure(f"missing engine tests: {sorted(missing)}")
    if target == "loopback" and LOOPBACK not in names:
        raise Failure("missing SRT loopback transfer")
    if target == "cerastream_transport" and not any(
        name.endswith("::in_process_loopback_send_and_stats_are_live") for name in names
    ):
        raise Failure("missing in-process SRT transfer")
    if not names or len(names) != len(set(names)):
        raise Failure(f"empty or duplicate test list: {target}")
    return names


def verify_result(output: str, name: str) -> None:
    # An isolated engine case re-execs itself once. Serial libtest prints the
    # parent name before that child runs; parallel libtest prints it afterwards.
    summary = re.compile(
        r"test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; "
        r"\d+ filtered out; finished in \d+\.\d+s"
    )
    lines = [line.rstrip() for line in output.splitlines() if line.strip()]
    events = [None if summary.fullmatch(line) else line for line in lines]
    start = "running 1 test"
    case = f"test {name} ..."
    passed = [start, f"{case} ok", None]
    notice = f"test {name} has been running for over 60 seconds"
    if notice in events:
        index = events.index(notice)
        if events[index - 1 : index + 2] == [start, notice, f"{case} ok"]:
            del events[index]
    if events not in (passed, [start, *passed, f"{case} ok", None], [start, case, *passed, "ok", None]):
        detail = "" if name == SD_PORTRAIT else f": {output}"
        raise Failure(f"expected one completed test named {name}{detail}")


def binaries(package: str) -> dict[str, Path]:
    targets = ["--bin", "cerastream"] if package == "cerastream" else ["--lib", "--tests"]
    result = subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "--no-run",
            "--message-format=json-render-diagnostics",
            "-p",
            package,
            *targets,
        ],
        cwd=ROOT,
        stdout=subprocess.PIPE,
        text=True,
        check=True,
    )
    found = {}
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if item["reason"] == "compiler-artifact" and item["profile"]["test"] and item["executable"]:
            found[item["target"]["name"]] = Path(item["executable"])
    expected = {"cerastream"}
    if package == "cerastream-transport":
        expected = {
            "cerastream_transport",
            "loopback",
            "reconnect",
            "rist_seam",
            "rtmp_conformance",
            "rtmp_remux",
            "trait_object",
        }
    if missing := expected - found.keys():
        raise Failure(f"missing compiled tests: {sorted(missing)}")
    return found


def verify_version(report: str, version: str) -> None:
    if report.splitlines() != [
        f"Built with SRT Library version: {version}",
        f"SRT Library version: {version}, clock type: GETTIME_MONOTONIC",
    ]:
        raise Failure(f"unexpected SRT version report for {version}: {report}")


def probe(deb: Path) -> Runtime:
    runtime, version = reference(deb)
    print(f"reference {runtime}", flush=True)
    report = traced(Command(["srt-live-transmit", "-version"], merge_stderr=True), runtime)
    verify_version(report, version)
    print(report.rstrip(), flush=True)
    for alias in ("libsrt.so.1.5", "libsrt-gnutls.so.1.5"):
        if (Path("/") / LIB / alias).resolve(strict=True) != runtime.path:
            raise Failure(f"wrong runtime alias: {alias}")
    return runtime


def run(deb: Path) -> None:
    runtime = probe(deb)
    for element in ("srtsrc", "srtsink"):
        traced(Command(["gst-inspect-1.0", element]), runtime)

    # Only execute artifacts reported by this build. List every group before
    # starting any test, then isolate each case as the normal nextest gate does.
    commands = []
    openh264 = []
    for package in ("cerastream-transport", "cerastream"):
        cwd = ROOT / "crates" / package
        for target, binary in binaries(package).items():
            required = target not in {"reconnect", "rtmp_remux", "rist_simple_profile"}
            listing = traced(Command([str(binary), "--list"], cwd, required), runtime)
            names = discover(listing)
            # This whole file is cfg(feature = "rist"), absent on the device.
            if target == "rist_simple_profile" and listing.strip() == "0 tests, 0 benchmarks":
                continue
            for name in select(target, names):
                args = [str(binary), "--include-ignored", "--exact", name]
                if target == "cerastream" and name in DECODER_CASES:
                    openh264.append(Command(args, cwd, required, decoder="openh264dec"))
                    if name == SD_PORTRAIT:
                        # Observe SD before either HD assertion can stop the run.
                        index = next((i for i, cmd in enumerate(commands) if cmd.decoder), len(commands))
                        sd_args = [str(binary), "--no-capture", *args[1:]]
                        commands.insert(index, Command(sd_args, cwd, required, decoder="avdec_h264"))
                    else:
                        commands.append(Command(args, cwd, required, decoder="avdec_h264"))
                else:
                    commands.append(Command(args, cwd, required))
    for command in commands + openh264:
        expectation = f" expected-decoder={command.decoder}" if command.decoder else ""
        print(f"running {command.args[-1]}{expectation}", flush=True)
        output = traced(command, runtime)
        verify_result(output, command.args[-1])
        print(output.rstrip(), flush=True)


if __name__ == "__main__":
    try:
        run(Path(sys.argv[1]))
    except Failure as error:
        sys.exit(str(error))
