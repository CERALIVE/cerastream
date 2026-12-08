use std::time::{Duration, Instant};

use crate::transport::ReconnectCancel;

use super::{ensure_startup, ffi, resolve, set_flag, Candidate, TransportConfig, TransportError};

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const ERR_CONNECT_POLL: i32 = -7;
const CONNECT_TIMEOUT: TransportError =
    TransportError::Connect(ffi::SRT_REJECT_REASON_SRT_REJ_TIMEOUT as i32);

pub(crate) fn connect_replacement(
    cfg: &TransportConfig,
    timeout_ms: i32,
    cancel: &ReconnectCancel,
) -> Result<ffi::SRTSOCKET, TransportError> {
    cancel.check()?;
    ensure_startup()?;
    let timeout = Duration::from_millis(u64::try_from(timeout_ms).unwrap_or_default());
    let mut reject = TransportError::Connect(-3);
    let addrs = resolve(cfg)?;
    crate::progress::step();
    for addr in addrs {
        cancel.check()?;
        // A failed asynchronous dial can leave its socket BROKEN; it cannot
        // be reused for another address, even in the same address family.
        let socket = Candidate::new(cfg, timeout_ms)?;
        let result = socket.dial_replacement(&addr, timeout, cancel);
        match result {
            Ok(()) => {
                socket.receive_sync(true)?;
                return Ok(socket.into_raw());
            }
            Err(error @ TransportError::ReconnectCancelled) => return Err(error),
            Err(error) => {
                reject = error;
                crate::progress::step();
            }
        }
    }
    Err(reject)
}

impl Candidate {
    fn dial_replacement(
        &self,
        addr: &std::net::SocketAddr,
        timeout: Duration,
        cancel: &ReconnectCancel,
    ) -> Result<(), TransportError> {
        self.receive_sync(false)?;
        let poll = ConnectPoll::new(self)?;
        cancel.check()?;
        let deadline = Instant::now() + timeout;
        self.dial(addr)?;
        poll.wait(deadline, cancel)
    }

    fn receive_sync(&self, synchronous: bool) -> Result<(), TransportError> {
        // SAFETY: SRTO_RCVSYN takes a native bool, and self owns the socket.
        unsafe { set_flag(self.0, ffi::SRT_SOCKOPT_SRTO_RCVSYN, &synchronous) }
            .map_err(|_| TransportError::Connect(-4))
    }
}

struct ConnectPoll<'a> {
    id: i32,
    socket: &'a Candidate,
}

const CONNECT_OUT: i32 = ffi::SRT_EPOLL_OPT_SRT_EPOLL_OUT as i32;
const CONNECT_ERR: i32 = ffi::SRT_EPOLL_OPT_SRT_EPOLL_ERR as i32;

impl<'a> ConnectPoll<'a> {
    fn new(socket: &'a Candidate) -> Result<Self, TransportError> {
        // SAFETY: libsrt is initialized; a successful ID belongs to this guard.
        let id = unsafe { ffi::srt_epoll_create() };
        if id < 0 {
            return Err(TransportError::Connect(ERR_CONNECT_POLL));
        }
        let poll = Self { id, socket };
        let events = CONNECT_OUT | CONNECT_ERR;
        // SAFETY: poll owns the ID, borrows a live socket, and events points to
        // a mask of the C API's expected type for the duration of the call.
        if unsafe { ffi::srt_epoll_add_usock(id, socket.0, &events) } < 0 {
            return Err(TransportError::Connect(ERR_CONNECT_POLL));
        }
        Ok(poll)
    }

    fn wait(&self, deadline: Instant, cancel: &ReconnectCancel) -> Result<(), TransportError> {
        let mut event = ffi::SRT_EPOLL_EVENT {
            fd: self.socket.0,
            events: 0,
        };
        loop {
            cancel.check()?;
            // SAFETY: the ID is live and event has space for the one requested result.
            match unsafe { ffi::srt_epoll_uwait(self.id, &mut event, 1, 0) } {
                0 => {}
                1 if event.events & CONNECT_ERR != 0 => {
                    return Err(self.socket.rejection());
                }
                1 => return Ok(()), // Only OUT and ERR were subscribed.
                _ => return Err(TransportError::Connect(ERR_CONNECT_POLL)),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CONNECT_TIMEOUT);
            }
            cancel.wait(remaining.min(POLL_INTERVAL))?;
        }
    }
}

impl Drop for ConnectPoll<'_> {
    fn drop(&mut self) {
        // SAFETY: the guard is the sole owner of the poll ID.
        if unsafe { ffi::srt_epoll_release(self.id) } < 0 {
            cerastream_core::jlog!(Warning, "SRT reconnect poll release failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::sync::mpsc;

    #[test]
    fn cancelling_an_unanswered_handshake_closes_its_native_candidate() {
        ensure_startup().unwrap();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        silent
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let addr = silent.local_addr().unwrap();
        let cancel = ReconnectCancel::default();
        let (done, result) = mpsc::channel();
        let (outcome, raw) = std::thread::scope(|scope| {
            scope.spawn(|| {
                let socket =
                    Candidate::new(&TransportConfig::loopback(addr.port()), 6_000).unwrap();
                let raw = socket.0;
                let outcome = socket.dial_replacement(&addr, Duration::from_secs(6), &cancel);
                drop(socket);
                done.send((outcome, raw)).unwrap();
            });
            // Real SRT induction reached a UDP peer that will never answer it.
            let induction = silent.recv_from(&mut [0u8; 256]);
            cancel.cancel();
            induction.expect("native handshake started before retirement");
            result
                .recv_timeout(Duration::from_secs(2))
                .expect("handshake did not exit on cancellation")
        });
        assert_eq!(outcome, Err(TransportError::ReconnectCancelled));
        // SAFETY: libsrt's diagnostic accepts any ID, including a closed socket.
        let state = unsafe { ffi::srt_getsockstate(raw) };
        assert!(matches!(
            state,
            ffi::SRT_SOCKSTATUS_SRTS_CLOSED | ffi::SRT_SOCKSTATUS_SRTS_NONEXIST
        ));
    }
}
