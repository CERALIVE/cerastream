//! The pure signal and policy half of the egress worker (ADR-0009 §3.5, §5, §6.4):
//! when to declare the link down, how far a replay rewinds, and how loudly to say
//! so. Split from the worker loop so each half stays independently testable — none
//! of this touches a socket, a lock or a thread.

/// `SRTO_SNDDATA` depth (packets) at which the early detector fires. ≈263 KB ≈
/// 350 ms of 6 Mbps against a 4–13 packet steady state, so it trips ~450 ms after
/// an all-links-down event — about 4.7 s before `send()` admits anything is
/// wrong (ADR-0009 §3.5).
pub(crate) const SND_BUF_ALARM_PKTS: i32 = 200;

/// How many consecutive samples an unchanged RTT must corroborate the depth
/// alarm for. At the 20 ms cadence that is 200 ms of frozen RTT — long enough
/// that a single stalled ACK cannot trip it, short enough to stay inside the
/// ~450 ms detection budget.
pub(crate) const RTT_STALE_SAMPLES: u32 = 10;

/// Cadence of the worker's `transport.stats()` poll — the same 20 ms the bitrate
/// loop already uses, so the detector reads exactly the signal ADR-0009 §3.5
/// measured.
pub(crate) const STATS_POLL_MS: u64 = 20;

/// How often an OPEN reconnect episode is pumped while the worker still has
/// productive work to do (a disk spool absorbing behind the ring). Bounding it
/// keeps the per-chunk `inner` lock traffic off the IPC's back; a blocked worker
/// pumps it every iteration instead.
pub(crate) const RECONNECT_POLL_MS: u64 = 20;

/// While the link stays down the edge log repeats at most this often, so the
/// per-chunk `eprintln!` that would otherwise fire ~570×/s at 6 Mbps becomes two
/// lines and a heartbeat (ADR-0009 §5).
const LINK_DOWN_LOG_REPEAT_MS: u64 = 5_000;

/// The `SRTO_SNDDATA`-depth + stale-RTT detector (ADR-0009 §3.5). Edge-triggered:
/// it reports the transition into the alarm, once, and re-arms when the signal
/// clears or a reconnect lands.
#[derive(Debug, Default)]
pub(crate) struct SendBufferDetector {
    last_rtt_ms: f64,
    last_peer_feedback: Option<u64>,
    stale_samples: u32,
    latched: bool,
    /// Deepest the buffer has been during the current stale-RTT run. A dead peer
    /// acks nothing, so depth only ever grows; anything shallower than this means
    /// the socket is still draining and the run is not evidence of a dead link.
    run_peak_pkts: i32,
}

impl SendBufferDetector {
    pub(super) fn continuous_feedback(&self, feedback: Option<u64>) -> bool {
        self.last_peer_feedback
            .zip(feedback)
            .is_some_and(|(previous, current)| current >= previous)
    }

    /// `true` when the peer answered since the last read.
    pub(crate) fn observe_peer_feedback(&mut self, feedback: Option<u64>) -> bool {
        let answered = self
            .last_peer_feedback
            .zip(feedback)
            .is_some_and(|(previous, current)| current > previous);
        if answered {
            self.stale_samples = 0;
            self.latched = false;
        }
        self.last_peer_feedback = feedback;
        answered
    }

    /// Feed one 20 ms sample; `true` exactly on the sample that declares the
    /// egress down.
    pub(crate) fn observe(&mut self, snd_buf_pkts: i32, rtt_ms: f64) -> bool {
        // A catch-up replay is deep AND stale-RTT too, so those two alone cannot
        // separate it from a dead peer. Drainage can: measured on the board, a
        // replay burst otherwise declares its own catch-up a link failure ~280 ms
        // after the reconnect that started it.
        if snd_buf_pkts < self.run_peak_pkts {
            self.stale_samples = 0;
            self.latched = false;
            self.run_peak_pkts = snd_buf_pkts;
            self.last_rtt_ms = rtt_ms;
            return false;
        }
        self.run_peak_pkts = snd_buf_pkts;
        if (rtt_ms - self.last_rtt_ms).abs() < f64::EPSILON {
            self.stale_samples = self.stale_samples.saturating_add(1);
        } else {
            self.last_rtt_ms = rtt_ms;
            self.stale_samples = 0;
        }
        let alarm = snd_buf_pkts >= SND_BUF_ALARM_PKTS && self.stale_samples >= RTT_STALE_SAMPLES;
        if !alarm {
            self.latched = false;
            return false;
        }
        if self.latched {
            return false;
        }
        self.latched = true;
        true
    }

    pub(crate) fn rearm(&mut self) {
        self.latched = false;
        self.stale_samples = 0;
        self.run_peak_pkts = 0;
        self.last_peer_feedback = None;
    }
}

/// How far back the replay resumes after a reconnect (ADR-0009 §6.4): the
/// packets still sitting in the send buffer at detection, plus `latency_ms` worth
/// of chunks — a packet can leave the send buffer and still be discarded by the
/// receiver's playout deadline, and the sender cannot tell the two apart.
#[must_use]
pub(crate) fn resume_rewind_chunks(
    snd_buf_pkts: i32,
    latency_ms: u32,
    max_bitrate_bps: u64,
    payload_size: usize,
) -> usize {
    let payload = (payload_size as u64).max(1);
    let in_flight = u64::try_from(snd_buf_pkts.max(0)).unwrap_or(0);
    let margin_bytes = u64::from(latency_ms).saturating_mul(max_bitrate_bps) / 8_000;
    usize::try_from(in_flight + margin_bytes / payload).unwrap_or(usize::MAX)
}

/// Media a replay sends at once. It starts at the edge of the window, so without a
/// head start any stall of the worker would age out what is due next.
const REPLAY_HEAD_START_MS: u64 = 250;
/// A replay's speed in quarters of the speed the media was produced at.
const REPLAY_SPEED: u64 = 5;
/// Media that may queue up on the way beyond what the round trip takes.
const REPLAY_QUEUE_MS: u64 = 150;
/// What libsrt reports until it has measured the round trip.
const SRT_INITIAL_RTT_MS: f64 = 100.0;

/// Paces a replay until it reaches live (ADR-0009 §6.3). libsrt has no congestion
/// control: handed more than the link carries, it drops media in the end. So a
/// replay runs faster than live only while nothing queues up, and never slower.
#[derive(Default)]
pub(crate) struct ReplayPace {
    /// Set once a connection was replaced. Before that nothing has to wait.
    replaying: bool,
    /// The media time that is due, in quarters of a millisecond, and as of when.
    due: Option<(u64, u64)>,
    rtt_ms: Option<f64>,
    queued: bool,
}

impl ReplayPace {
    pub(crate) fn start() -> Self {
        Self {
            replaying: true,
            ..Self::default()
        }
    }

    /// One stats sample: the round trip, and how much media is not acknowledged.
    pub(crate) fn observe(&mut self, rtt_ms: f64, unacked_ms: u64) {
        if (rtt_ms - SRT_INITIAL_RTT_MS).abs() > f64::EPSILON {
            self.rtt_ms = Some(self.rtt_ms.map_or(rtt_ms, |least| least.min(rtt_ms)));
        }
        self.queued = self
            .rtt_ms
            .is_some_and(|rtt_ms| unacked_ms > rtt_ms as u64 * REPLAY_SPEED / 4 + REPLAY_QUEUE_MS);
    }

    /// How long a chunk still has to wait. `oldest_ms` is the edge of the window.
    pub(crate) fn wait_ms(&mut self, produced_ms: u64, oldest_ms: u64, now_ms: u64) -> u64 {
        if !self.replaying {
            return 0;
        }
        let speed = if self.queued { 4 } else { REPLAY_SPEED };
        let (due, at_ms) = self.due.get_or_insert((
            (produced_ms.max(oldest_ms) + REPLAY_HEAD_START_MS) * 4,
            now_ms,
        ));
        *due += now_ms.saturating_sub(*at_ms) * speed;
        *at_ms = now_ms;
        (produced_ms * 4).saturating_sub(*due).div_ceil(speed)
    }
}

/// Edge-triggered, rate-limited link-state logging (ADR-0009 §5): one line when
/// the link goes down, one when it comes back, and at most one heartbeat every
/// [`LINK_DOWN_LOG_REPEAT_MS`] in between.
#[derive(Debug, Default)]
pub(crate) struct LinkEdgeLog {
    down: bool,
    last_ms: u64,
}

impl LinkEdgeLog {
    /// `true` when this call actually emitted a line.
    pub(crate) fn note_down(&mut self, now_ms: u64, why: &str) -> bool {
        let due = !self.down || now_ms.saturating_sub(self.last_ms) >= LINK_DOWN_LOG_REPEAT_MS;
        if due {
            cerastream_core::jlog!(Info, "egress link down: {why}");
            self.down = true;
            self.last_ms = now_ms;
        }
        due
    }

    /// `true` when this call actually emitted a line.
    pub(crate) fn note_up(&mut self, now_ms: u64) -> bool {
        if !self.down {
            return false;
        }
        cerastream_core::jlog!(Info, "egress link up: transport resumed");
        self.down = false;
        self.last_ms = now_ms;
        true
    }
}
