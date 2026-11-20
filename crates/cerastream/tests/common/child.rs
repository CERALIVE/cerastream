use std::io::{self, ErrorKind};
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fd::OwnedFd;
use rustix::io::Errno;
use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};

const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct OwnedChild {
    child: Child,
    pidfd: OwnedFd,
    label: &'static str,
    reaped: bool,
}

impl OwnedChild {
    pub fn spawn(label: &'static str, command: &mut Command) -> Self {
        let child = command
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {label}: {e}"));
        let pid = Pid::from_child(&child);
        let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                let cleanup = kill_and_reap_without_pidfd(child).map_or_else(
                    |error| format!("cleanup failed: {error}"),
                    |status| format!("reaped status={status}"),
                );
                panic!("subscribe to {label} ({pid}) exit: {e}; {cleanup}");
            }
        };
        Self {
            child,
            pidfd,
            label,
            reaped: false,
        }
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    pub fn stop(mut self, signal: Signal) -> ExitStatus {
        let budget = if signal == Signal::KILL {
            KILL_TIMEOUT
        } else {
            EXIT_TIMEOUT
        };
        self.signal_and_reap(signal, budget).unwrap_or_else(|e| {
            panic!(
                "{} did not exit after {signal:?} within {budget:?}: {e}",
                self.label
            )
        })
    }

    fn signal_and_reap(&mut self, signal: Signal, budget: Duration) -> io::Result<ExitStatus> {
        match pidfd_send_signal(&self.pidfd, signal) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(e) => return Err(e.into()),
        }
        let mut exit = [PollFd::new(&self.pidfd, PollFlags::IN)];
        let deadline = Instant::now() + budget;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(ErrorKind::TimedOut)?;
            let timeout = Timespec::try_from(remaining).expect("process exit budget fits timespec");
            match poll(&mut exit, Some(&timeout)) {
                Ok(0) => return Err(ErrorKind::TimedOut.into()),
                Ok(_) => break,
                Err(Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let status = self
            .child
            .try_wait()?
            .ok_or_else(|| io::Error::other("pidfd ready before child exit"))?;
        self.reaped = true;
        println!(
            "CLEANUP {} pid={} reaped status={status}",
            self.label,
            self.child.id()
        );
        Ok(status)
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if let Err(e) = self.signal_and_reap(Signal::KILL, KILL_TIMEOUT) {
            eprintln!(
                "CLEANUP FAILED {} pid={}: SIGKILL/reap deadline {KILL_TIMEOUT:?}: {e}",
                self.label,
                self.child.id()
            );
        }
    }
}

pub(super) fn kill_and_reap_without_pidfd(mut child: Child) -> io::Result<ExitStatus> {
    let (send, exited) = mpsc::sync_channel(1);
    // This path is already failing: request SIGKILL before handing the only
    // Child handle to the reaper. The child remains waitable if it exits first.
    let kill = child.kill();
    thread::Builder::new()
        .name("child-exit-fallback".into())
        .spawn(move || {
            let _ = send.send(child.wait());
        })?;
    exited.recv_timeout(KILL_TIMEOUT).map_err(|e| {
        io::Error::other(format!(
            "fallback reap deadline {KILL_TIMEOUT:?}: {e}; SIGKILL result: {kill:?}"
        ))
    })?
}
