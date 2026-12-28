"""Observe the first and only invocation of the held-reader case on Ubuntu."""

import ctypes
import os
import re
import select
import signal
import subprocess
import sys
from pathlib import Path
from time import monotonic

# Three reader waits and two graph-release waits are bounded at 30s each.
DEBUGGER_SECONDS = 180
CLEANUP_SECONDS = 5
CHILDREN = Path("/proc/thread-self/children")
PR_SET_CHILD_SUBREAPER = 36
PR_GET_CHILD_SUBREAPER = 37


def cleanup(debugger: subprocess.Popen[str]) -> bool:
    """Reap GDB first, then any inferior it orphaned, even in another session."""
    deadline = monotonic() + CLEANUP_SECONDS
    if debugger.returncode is None:
        debugger.kill()
    if debugger.stdout is not None:
        debugger.stdout.close()
    debugger.wait(timeout=max(0, deadline - monotonic()))
    orphaned = False
    while children := CHILDREN.read_text().split():
        orphaned = True
        for child in children:
            pid = int(child)
            fd = os.pidfd_open(pid)
            try:
                # A direct child cannot be recycled before we wait for it.
                if os.waitpid(pid, os.WNOHANG)[0]:
                    continue
                try:
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
                except ProcessLookupError:
                    pass  # Exited after WNOHANG. Still require a successful reap below.
                remaining = deadline - monotonic()
                if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                    raise RuntimeError("reader inferior cleanup deadline exceeded")
                if not os.waitpid(pid, os.WNOHANG)[0]:
                    raise RuntimeError("reader inferior not reaped")
            finally:
                os.close(fd)
    return orphaned


def run_debugger(argv: list[str], cwd: Path, env: dict[str, str]) -> tuple[int, str]:
    # This Linux CI runner is single-threaded and executes one case at a time.
    # Refuse shared custody rather than ever signalling an unrelated child.
    if CHILDREN.read_text().strip() or len(os.listdir("/proc/self/task")) != 1:
        raise RuntimeError("reader debugger requires exclusive child ownership")
    if signal.getsignal(signal.SIGCHLD) != signal.SIG_DFL:
        raise RuntimeError("reader debugger requires waitable children")
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    previous = ctypes.c_int()
    if prctl(PR_GET_CHILD_SUBREAPER, ctypes.byref(previous), 0, 0, 0) or prctl(
        PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0
    ):
        raise OSError(ctypes.get_errno(), "cannot adopt debugger children")
    interrupted = 0

    def cancel(signum: int, _frame: object) -> None:
        # Do not throw in the middle of spawning, adopting or reaping a child.
        nonlocal interrupted
        interrupted = signum

    handlers = {}
    try:
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            handlers[sig] = signal.signal(sig, cancel)
        if interrupted:
            raise RuntimeError(f"reader debugger interrupted by signal {interrupted}")
        deadline = monotonic() + DEBUGGER_SECONDS
        debugger = subprocess.Popen(
            argv,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        try:
            while not interrupted:
                remaining = deadline - monotonic()
                if remaining <= 0:
                    raise RuntimeError("reader debugger deadline exceeded")
                try:
                    output, _ = debugger.communicate(timeout=min(remaining, 0.1))
                    break
                except subprocess.TimeoutExpired:
                    continue
        finally:
            orphaned = cleanup(debugger)
    finally:
        for sig, handler in handlers.items():
            signal.signal(sig, handler)
        if prctl(PR_SET_CHILD_SUBREAPER, previous.value, 0, 0, 0):
            raise OSError(ctypes.get_errno(), "cannot restore child adoption policy")
    if interrupted:
        raise RuntimeError(f"reader debugger interrupted by signal {interrupted}")
    if orphaned:
        raise RuntimeError("reader debugger left a child behind")
    return debugger.returncode, output


def frames(report: str) -> None:
    """Print bounded module offsets, never raw mappings, arguments or locals."""
    mappings = []
    for line in report.splitlines():
        fields = line.split()
        if len(fields) >= 6 and fields[0].startswith("0x") and "x" in fields[4]:
            module = Path(fields[5]).name
            if re.fullmatch(r"[\w.+-]+", module):
                mappings.append((int(fields[0], 16), int(fields[1], 16), int(fields[3], 16), module))

    def location(address: str) -> str:
        pc = int(address, 16)
        for start, end, offset, module in mappings:
            if start <= pc < end:
                return f"{module}+{pc - start + offset:#x}"
        return "unmapped"

    if fault := re.search(r"(?m)^reader-pc (0x[0-9a-f]+)$", report):
        print(f"fault-pc={location(fault[1])}", file=sys.stderr)
    thread = "fault"
    count = 0
    for line in report.splitlines():
        if header := re.match(r"Thread (\d+) \(", line):
            thread = header[1]
        frame = re.match(r"#(\d+)\s+(0x[0-9a-f]+) in ([\w:?.@]+)", line)
        if not frame:
            continue
        print(f"thread={thread} frame={frame[1]} {location(frame[2])} {frame[3]}", file=sys.stderr)
        count += 1
        if count == 64:
            break


def observe(args: list[str], cwd: Path, env: dict[str, str]) -> tuple[int, int, str]:
    # Only the inferior gets loader tracing. GDB's own PID and exit status
    # cannot stand in for the test's, particularly when it stops on a signal.
    prefix = env.pop("LD_DEBUG_OUTPUT")
    env.pop("LD_DEBUG")
    env["DEBUGINFOD_URLS"] = ""
    report = Path(prefix).with_name("reader.log")
    options = [
        "-iex",
        "set auto-load off",
        "-iex",
        "set debuginfod enabled off",
        "-ex",
        f"set logging file {report}",
        "-ex",
        f"set environment LD_DEBUG_OUTPUT {prefix}",
        "-x",
        str(Path(__file__).with_name("srt-reader.gdb")),
    ]
    returncode, output = run_debugger(
        ["gdb", "-nx", "--batch", "--return-child-result", *options, "--args", *args],
        cwd,
        env,
    )
    text = report.read_text(errors="replace")
    pid = re.search(r"(?m)^\*\s+1\s+process (\d+)\s", text)
    status = re.findall(r"(?m)^reader-(exit|signal) (\d+)$", text)
    if not pid or len(status) != 1:
        raise RuntimeError("missing or ambiguous GDB reader result")
    kind, value = status[0]
    for call in re.findall(r"(?m)^reader-call (srt_listen(?:_callback)?)$", text):
        print(f"reader first entry: {call}", file=sys.stderr)
    print(f"reader inferior={pid[1]} {kind}={value}", file=sys.stderr)
    if kind == "signal":
        if not 0 < int(value) <= 64:
            raise RuntimeError("invalid GDB reader signal")
        frames(text)
        return int(pid[1]), -int(value), output
    if returncode != int(value):
        raise RuntimeError("GDB and reader exit status disagree")
    return int(pid[1]), returncode, output
