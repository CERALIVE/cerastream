# `KillMode` helper-survival probe

Answers one question about [`../../systemd/cerastream.service`](../../systemd/cerastream.service):

> when this unit dies, does libuvc's kernel-driver reattach helper live long
> enough to hand the UVC interfaces back to `uvcvideo`?

## Why this exists

libuvc detaches `uvcvideo` to claim a camera and re-attaches it from
`uvc_close()`. `SIGKILL` and the watchdog's `SIGABRT` run no user code at all, so
libuvc forks a helper at claim time whose wakeup is the pipe EOF the kernel
delivers on the holder's death; the helper does the rebind from outside the dead
process. It double-forks and `setsid()`s, so it leaves the process **group** —
but nothing moves it out of the **cgroup**.

`KillMode=mixed` signals the main process and then SIGKILLs every *remaining*
process in the unit cgroup. That is the helper. The repair the guard exists to
perform was being killed a few milliseconds before it ran, leaving both UVC
interfaces bound to no driver until someone physically replugged the camera.

## What it actually tests

The unit under test is **generated from the shipped unit file**, so every
kill-relevant directive is byte-identical to production. It substitutes only:
`ExecStart`, `Description`, `SyslogIdentifier`, `RuntimeDirectory` (renamed so it
can never collide with a live `cerastream.service`), `Restart=no`, `WatchdogSec`
(shortened for the watchdog fault), the `After=`/`Wants=` ordering lines, and of
course `KillMode` itself.

`holder.c` reproduces the guard's shape — `pipe2(O_CLOEXEC)`, double fork,
`setsid()`, close every inherited fd, block on `read()` until EOF, then repair —
with one substitution: the repair is creating a marker file rather than issuing
`USBDEVFS_CONNECT`. **No camera and no USB device is touched.** Whether the
helper is alive to do its work is decided by `KillMode` identically for a marker
file and for an ioctl. The post-EOF delay models the guard's real `EBUSY` retry
loop (25 ms × up to 80 attempts), which is what makes the repair interruptible.

## Running it

Needs systemd, a C compiler, and root (system manager) or a running user manager.

```sh
# system manager (authoritative; run as root)
packaging/tests/killmode-helper-survival/probe.sh process kill9 5

# per-user manager (no root; same manager code, same kill semantics)
PROBE_USER=1 packaging/tests/killmode-helper-survival/probe.sh process kill9 5
```

Arguments: `<mixed|process> <stop|kill9|watchdog> [runs] [helper-delay-ms]`.
`stop` is `systemctl stop`, `kill9` is `kill -9 $MainPID`, and `watchdog` waits
for systemd's own `WatchdogSec` `SIGABRT` — the three ways this unit dies.

`repair_marker=yes` on every run is a PASS. Recorded result at the time the
directive was changed, across all three faults:

| `KillMode` | repairs completed |
|-----------|-------------------|
| `mixed`   | **0 / 15** |
| `process` | **15 / 15** |

It is not wired into CI — CI containers have no systemd. The CI-enforced half of
this is `packaging/package-contract.sh`, which fails the build if the unit ever
stops saying `KillMode=process`.
