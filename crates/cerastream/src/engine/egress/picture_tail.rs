//! The local mux takes one access unit per video buffer. Its PES start
//! identifies the picture, not the boundaries of the seven-packet groups.
use super::{AtomicBool, Duration, EgressHandles, EgressWorker, Interrupted, Ordering};
use crate::engine::types::TS_PACKET_LEN as TS;

const WINDOW: Duration = Duration::from_millis(100);

impl EgressHandles {
    pub(in crate::engine) fn healthy_for_tail(&self, request: &AtomicBool) -> bool {
        !self.stop.load(Ordering::Acquire)
            && !self.down.load(Ordering::Acquire)
            && !self.terminal.load(Ordering::Acquire)
            && !self.reconnect_in_flight.load(Ordering::Acquire)
            && !request.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub(super) struct PictureTail {
    picture: Option<Picture>,
    // A reduced payload may have sent only six packets of the current group.
    offset: usize,
}

struct Picture {
    pid: u16,
    next: u8,
    left: Option<usize>,
}

fn payload(ts: &[u8; TS]) -> Option<&[u8]> {
    if ts[0] != 0x47 || ts[1] & 0x80 != 0 || ts[3] & 0xd0 != 0x10 {
        return None;
    }
    let mut data = &ts[4..];
    if ts[3] & 0x20 != 0 {
        if data[0] != 0 && data[1] & 0x80 != 0 {
            return None;
        }
        data = data.get(1 + usize::from(data[0])..)?;
    }
    (!data.is_empty()).then_some(data)
}

impl Picture {
    fn start(pid: u16, ts: &[u8; TS]) -> Option<Self> {
        let data = payload(ts)?;
        let header = data.get(..9)?;
        if !(0x10..0x1fff).contains(&pid)
            || !header.starts_with(&[0, 0, 1])
            || header[3] & 0xf0 != 0xe0
            || header[6] & 0xc0 != 0x80
            || 9 + usize::from(header[8]) > data.len()
        {
            return None;
        }
        let size = usize::from(u16::from_be_bytes([header[4], header[5]]));
        Some(Self {
            pid,
            next: ts[3] & 15,
            // Large pictures use zero length: the next start ends this one.
            left: (size != 0).then_some(size + 6),
        })
    }
}

impl PictureTail {
    // Only an ordinary successful send may establish a new picture. During
    // finish, even a start in the middle of a group is an absolute fence.
    fn packet(&mut self, ts: &[u8; TS], live: bool) -> bool {
        let pid = u16::from_be_bytes([ts[1], ts[2]]) & 0x1fff;
        if ts[0] != 0x47 || ts[1] & 0x80 != 0 {
            self.picture = None;
            return false;
        }
        if ts[1] & 0x40 != 0 {
            if self.picture.as_ref().is_some_and(|p| p.pid == pid) {
                self.picture = None;
            }
            if live {
                if let Some(start) = Picture::start(pid, ts) {
                    self.picture = Some(start);
                }
            } else {
                return false;
            }
        }
        let Some(p) = self.picture.as_mut().filter(|p| p.pid == pid) else {
            return false;
        };
        let Some(data) = payload(ts).filter(|_| ts[3] & 15 == p.next) else {
            self.picture = None;
            return false;
        };
        p.next = (p.next + 1) & 15;
        if let Some(left) = &mut p.left {
            if data.len() >= *left {
                let exact = data.len() == *left;
                self.picture = None;
                return exact;
            }
            *left -= data.len();
        }
        true
    }

    pub(super) fn record(&mut self, group: &[u8], result: &Result<usize, Interrupted>) {
        let accepted = match result {
            Ok(n) if *n == group.len() => *n,
            Err(Interrupted::BeforePart(prefix)) => {
                self.offset = *prefix;
                *prefix
            }
            Ok(_) | Err(Interrupted::Full) => {
                self.picture = None;
                return;
            }
        };
        if !group.len().is_multiple_of(TS) || !accepted.is_multiple_of(TS) {
            self.picture = None;
            return;
        }
        for packet in group[..accepted].as_chunks::<TS>().0 {
            self.packet(packet, true);
        }
    }

    pub(super) fn finish(mut self, worker: &EgressWorker, buf: &mut Vec<u8>) {
        let h = &worker.handles;
        let remaining = || {
            if !h.healthy_for_tail(&worker.reconnect_request) {
                return Duration::ZERO;
            }
            h.operator_stop
                .lock()
                .map_or(Duration::ZERO, |at| WINDOW.saturating_sub(at.elapsed()))
        };
        while self.picture.is_some() {
            let wait = remaining();
            if wait.is_zero() {
                return;
            }
            let Some(pending) = h.ring.next_unsent(buf, wait) else {
                return;
            };
            if pending.discontinuous || !buf.len().is_multiple_of(TS) {
                return;
            }
            let offset = std::mem::take(&mut self.offset);
            let mut selected = 0;
            for pos in (offset..buf.len()).step_by(TS) {
                let Some(packet) = buf[pos..].first_chunk::<TS>() else {
                    return;
                };
                if self.packet(packet, false) {
                    buf.copy_within(pos..pos + TS, selected);
                    selected += TS;
                }
                if self.picture.is_none() {
                    break;
                }
            }
            // One bounded SRT offer per part. Never enter the normal full
            // buffer retry loop, reconnect, or hand anything to disk.
            let size = worker
                .payload_size
                .clamp(1, cerastream_transport::PAYLOAD_FULL);
            for part in buf[..selected].chunks(size) {
                if remaining().is_zero() {
                    return;
                }
                let Ok(accepted) = worker.transport.send(part) else {
                    return;
                };
                if accepted > 0 {
                    h.accepted.lock().record(part, accepted);
                    worker.liveness.record(worker.ctx.now_ms());
                    worker.ctx.trace_first_send(&worker.liveness);
                }
                if accepted != part.len() {
                    return;
                }
            }
            if offset + selected == buf.len() {
                h.ring.commit_sent(pending.seq);
            } else if self.picture.is_some() {
                h.ring.discard_mixed_tail(pending.seq);
            }
        }
    }
}
