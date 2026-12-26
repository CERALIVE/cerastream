//! The SRT pacing floor (`SRTO_MININPUTBW`), on real libsrt sockets except where a
//! healthy one cannot be made to refuse it.

use std::net::UdpSocket;
use std::path::Path;
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::super::*;
use crate::srt::read_flag;
use crate::srt::test_listener::Listener;
use crate::transport::PAYLOAD_FULL;

/// libsrt's default send buffer, in packets. The send after it blocks.
const SEND_BUFFER_PKTS: usize = 8_192;

/// Bounds every wait. A passing run never gets near it.
const BOUND: Duration = Duration::from_secs(5);

/// `SRTO_MININPUTBW` (B/s) on the transport's live socket.
fn live_floor(transport: &SrtTransport) -> i64 {
    let sock = transport.live_socket().expect("a live socket");
    read_flag(sock, ffi::SRT_SOCKOPT_SRTO_MININPUTBW).expect("SRTO_MININPUTBW is readable")
}

/// Turn a frozen `srt_send` into an error after `BOUND`. Without this an unfixed
/// build hangs the test process, because even `srt_close` waits on the freeze.
fn limit_blocked_sends(transport: &SrtTransport) {
    let sock = transport.live_socket().expect("a live socket");
    let timeout_ms = BOUND.as_millis() as i32;
    // SAFETY: `sock` is live and SRTO_SNDTIMEO takes an `int`.
    let rc = unsafe {
        ffi::srt_setsockflag(
            sock,
            ffi::SRT_SOCKOPT_SRTO_SNDTIMEO,
            std::ptr::from_ref(&timeout_ms).cast(),
            std::mem::size_of::<i32>() as i32,
        )
    };
    assert_eq!(rc, 0, "SRTO_SNDTIMEO is settable on a live socket");
}

/// A UDP hop in front of a receiver. While a test holds `acks`, nothing the
/// receiver answers reaches the sender, so no send-buffer space is freed.
struct AckGate {
    port: u16,
    acks: Arc<Mutex<()>>,
}

impl AckGate {
    fn before(receiver: u16) -> Self {
        let bind = || {
            let socket = UdpSocket::bind("127.0.0.1:0").expect("bind a relay socket");
            // Only ends the relay threads once the test has closed both ends.
            socket.set_read_timeout(Some(BOUND)).unwrap();
            Arc::new(socket)
        };
        let (front, back) = (bind(), bind());
        back.connect(("127.0.0.1", receiver)).unwrap();
        let port = front.local_addr().unwrap().port();
        let sender = Arc::new(OnceLock::new());
        let acks = Arc::new(Mutex::new(()));
        {
            let (front, back, sender) = (front.clone(), back.clone(), sender.clone());
            std::thread::spawn(move || {
                let mut packet = [0; 2_048];
                while let Ok((len, from)) = front.recv_from(&mut packet) {
                    sender.get_or_init(|| from);
                    let _ = back.send(&packet[..len]);
                }
            });
        }
        let gate = Arc::clone(&acks);
        std::thread::spawn(move || {
            let mut packet = [0; 2_048];
            while let Ok(len) = back.recv(&mut packet) {
                let _open = gate.lock();
                let _ = front.send_to(&packet[..len], sender.get().unwrap());
            }
        });
        Self { port, acks }
    }
}

/// Return once the kernel reports the thread at `task` asleep.
fn wait_until_asleep(task: &Path) {
    let deadline = Instant::now() + BOUND;
    loop {
        let stat = std::fs::read_to_string(task.join("stat")).expect("the thread is alive");
        // `tid (name) state ...`
        if stat.rsplit(") ").next().unwrap().starts_with('S') {
            return;
        }
        assert!(Instant::now() < deadline, "the thread never slept: {stat}");
        std::thread::yield_now();
    }
}

fn send_timeout(transport: &SrtTransport) -> i32 {
    read_flag(
        transport.live_socket().unwrap(),
        ffi::SRT_SOCKOPT_SRTO_SNDTIMEO,
    )
    .unwrap()
}

#[test]
fn send_wait_policy_survives_socket_replacement() {
    for (limited, expected) in [(true, 250), (false, -1)] {
        let first = Listener::bind();
        let replacement = Listener::bind();
        let transport = SrtTransport::srtla_feed().unwrap();
        let mut cfg = TransportConfig::loopback(first.port);
        cfg.limit_send_wait = limited;
        transport.start(&cfg).unwrap();
        let initial = send_timeout(&transport);
        cfg.port = replacement.port;
        transport
            .reconnect(&cfg, &ReconnectCancel::default())
            .unwrap();
        assert_eq!([initial, send_timeout(&transport)], [expected; 2]);
    }
}

#[test]
fn a_full_buffer_accepts_the_same_packet_when_acks_resume() {
    let listener = Listener::bind();
    let link = AckGate::before(listener.port);
    let transport = SrtTransport::srtla_feed().unwrap();
    // Keep local late-packet expiry outside the entire test budget.
    let cfg = TransportConfig::loopback(link.port).with_latency_ms(15_000);
    transport.start(&cfg).unwrap();
    assert_eq!(send_timeout(&transport), 250);
    let held = link.acks.try_lock_for(BOUND).unwrap();
    let packet = [0x47; PAYLOAD_FULL];
    let deadline = Instant::now() + BOUND;
    for _ in 1..SEND_BUFFER_PKTS {
        assert!(Instant::now() < deadline);
        assert_eq!(transport.send(&packet), Ok(PAYLOAD_FULL));
    }
    assert_eq!(transport.send(&[0x47; 2 * PAYLOAD_FULL]), Ok(PAYLOAD_FULL));
    assert_eq!(transport.send(&packet), Err(TransportError::SendBufferFull));
    let full = transport.stats().unwrap();
    assert_eq!(full.send_buf_pkts, Some(SEND_BUFFER_PKTS as i32));
    let feedback = full.peer_feedback_packets.unwrap();
    drop(held);
    loop {
        let stats = transport.stats().unwrap();
        assert!(
            Instant::now() < deadline,
            "no acknowledged space: {stats:?}"
        );
        if stats.peer_feedback_packets.unwrap() > feedback
            && stats.send_buf_pkts.unwrap() < SEND_BUFFER_PKTS as i32
        {
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(transport.send(&packet), Ok(PAYLOAD_FULL));
}

/// After an outage the replay fills libsrt's send buffer, and `srt_send` keeps the
/// socket's send lock while it waits for an ACK to free space. Setting an option
/// takes the connection lock and then waits for that send lock, and libsrt needs
/// the connection lock to process the ACK. A floor change made from the bitrate
/// thread at that moment therefore froze the stream for good, and Stop with it.
#[test]
fn a_floor_change_during_a_blocked_send_never_freezes_the_stream() {
    // Given: a sender blocked inside `srt_send` on a full send buffer.
    let listener = Listener::bind();
    let link = AckGate::before(listener.port);
    let transport = Arc::new(SrtTransport::srtla_feed().expect("reaper thread must spawn"));
    transport.set_input_rate_floor(5_000);
    transport
        .start(&TransportConfig::loopback(link.port))
        .expect("connect to in-process listener");
    limit_blocked_sends(&transport);
    let acks_held = link.acks.lock();
    let (full, buffer_full) = mpsc::channel();
    let sender = {
        let transport = Arc::clone(&transport);
        std::thread::spawn(move || {
            let packet = [0x47; PAYLOAD_FULL];
            for _ in 0..SEND_BUFFER_PKTS {
                transport.send(&packet).expect("the send buffer has room");
            }
            let task = std::fs::read_link("/proc/thread-self").expect("this thread's /proc entry");
            full.send(Path::new("/proc").join(task)).unwrap();
            [transport.send(&packet), transport.send(&packet)]
        })
    };
    wait_until_asleep(&buffer_full.recv_timeout(BOUND).expect("the buffer fills"));

    // When: the bitrate thread changes the floor, and then the ACKs arrive.
    let (changed, change_returned) = mpsc::channel();
    let controller = {
        let transport = Arc::clone(&transport);
        std::thread::spawn(move || {
            transport.set_input_rate_floor(1_500);
            let _ = changed.send(());
        })
    };
    let change_returned = change_returned.recv_timeout(BOUND / 2);
    drop(acks_held);
    let sent = sender.join().expect("sender thread joins");
    controller.join().expect("controller thread joins");
    let floor = live_floor(&transport);
    drop(transport);
    drop(listener);

    // Then: the stream went on, and its next send took the new floor.
    assert_eq!(
        sent,
        [Ok(PAYLOAD_FULL), Ok(PAYLOAD_FULL)],
        "the blocked send never saw the ACKs"
    );
    assert_eq!(
        change_returned,
        Ok(()),
        "the floor change waited for the blocked send"
    );
    assert_eq!(floor, 187_500);
}

/// The floor is on the socket before any packet is sent, in bytes per second; a
/// transport without one keeps libsrt's 0. On Rock, HDMI Starts queued 36-46
/// packets in the first second at a 10 ms RTT because libsrt paced at its low
/// first estimate, and that backlog sent the adaptive target to its floor.
#[test]
fn the_input_rate_floor_is_on_the_socket_before_the_first_packet() {
    for (floor_kbps, expected) in [(None, 0), (Some(5_000), 625_000)] {
        let listener = Listener::bind();
        let transport = SrtTransport::srtla_feed().expect("reaper thread must spawn");
        if let Some(kbps) = floor_kbps {
            transport.set_input_rate_floor(kbps);
        }
        transport
            .start(&TransportConfig::loopback(listener.port).with_latency_ms(200))
            .expect("connect to in-process listener");
        let applied = live_floor(&transport);
        drop(transport);
        drop(listener);
        assert_eq!(applied, expected, "a {floor_kbps:?} kbps floor, in B/s");
    }
}

/// Across the range the engine admits (1 to 100 000 kbps), a live change waits for
/// the next send and reaches the socket with it. A reconnect applies the latest
/// value, here one no send ever carried, and not the Start's.
#[test]
fn a_live_floor_reaches_the_socket_with_the_next_send_and_the_next_connect() {
    let listeners = [Listener::bind(), Listener::bind()];
    let transport = SrtTransport::srtla_feed().expect("reaper thread must spawn");
    let cfg = |listener: &Listener| TransportConfig::loopback(listener.port).with_latency_ms(200);

    transport.set_input_rate_floor(5_000);
    transport
        .start(&cfg(&listeners[0]))
        .expect("connect to the first listener");
    let mut readings = vec![live_floor(&transport)];
    for kbps in [1, 100_000, 1_500] {
        transport.set_input_rate_floor(kbps);
        readings.push(live_floor(&transport));
        assert_eq!(transport.send(&[0x47; 188]), Ok(188));
        readings.push(live_floor(&transport));
    }
    transport.set_input_rate_floor(2_000);
    transport
        .reconnect(&cfg(&listeners[1]), &ReconnectCancel::default())
        .expect("reconnect to the second listener");
    readings.push(live_floor(&transport));
    drop(transport);
    drop(listeners);

    assert_eq!(
        readings,
        [
            625_000, // Start at 5000 kbps
            625_000, 125, // 1 kbps: recorded, then sent
            125, 12_500_000, // 100 000 kbps
            12_500_000, 187_500, // 1500 kbps
            250_000, // 2000 kbps, then a reconnect
        ],
        "SRTO_MININPUTBW in B/s"
    );
}

/// The rate libsrt keeps its sending below, as it reports it.
fn send_limit_kbps(transport: &SrtTransport) -> f64 {
    let sock = transport.live_socket().expect("a live socket");
    // SAFETY: the test's transport keeps `sock` open.
    let stats = unsafe { srt::bstats(sock) }.expect("stats of a live socket");
    stats.mbpsMaxBW * 1_000.0
}

/// Send media at `kbps` like a live source, a slice every 20 ms, for as long as `go_on`
/// wants. It gets libsrt's limit after each slice.
fn stream(transport: &SrtTransport, kbps: usize, mut go_on: impl FnMut(f64) -> bool) {
    const SLICE_MS: usize = 20;
    let slice = vec![0x47; kbps * SLICE_MS / 8];
    let mut due = Instant::now();
    loop {
        assert_eq!(transport.send(&slice), Ok(slice.len()));
        due += Duration::from_millis(SLICE_MS as u64);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if !go_on(send_limit_kbps(transport)) {
            return;
        }
    }
}

/// A passthrough camera that returns goes on with the connection of the black picture.
/// libsrt then still kept to the black picture's rate until it had measured the camera:
/// over a second of video queued up, and it took 6 s to catch up.
#[test]
fn without_a_floor_new_media_is_not_held_to_the_old_rate() {
    const BLACK_KBPS: usize = 500;
    const CAMERA_KBPS: usize = 12_000;
    let listener = Listener::bind();
    let transport = SrtTransport::srtla_feed().expect("reaper thread must spawn");
    transport.set_input_rate_floor(BLACK_KBPS as u32);
    transport
        .start(&TransportConfig::loopback(listener.port))
        .expect("connect to in-process listener");
    let deadline = Instant::now() + BOUND;
    stream(&transport, BLACK_KBPS, |limit| {
        assert!(
            Instant::now() < deadline,
            "never measured the black picture"
        );
        limit > 2.0 * BLACK_KBPS as f64
    });

    transport.set_input_rate_floor(0);
    let mut limits = Vec::new();
    // Past the time without a limit, and one more second for libsrt's own measurement.
    stream(&transport, CAMERA_KBPS, |limit| {
        limits.push(limit);
        limits.len() < 200
    });

    // libsrt takes a new floor with its next timer or ACK.
    let held = limits[5..].iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        held > CAMERA_KBPS as f64 / 2.0,
        "held to {held} kbps: {limits:?}"
    );
    let last = *limits.last().unwrap();
    assert!(
        last < 2.0 * CAMERA_KBPS as f64,
        "libsrt no longer paces by what it measures: {last} kbps"
    );
    assert_eq!(live_floor(&transport), 0);
}

/// The time without a limit ends early with a new target, as when the next graph encodes
/// again, and with a new connection, which has nothing old to forget.
#[test]
fn a_new_target_or_connection_ends_the_time_without_a_limit() {
    let transport = SrtTransport::srtla_feed().expect("reaper thread must spawn");
    let (kept, next) = (TestSock::new(), TestSock::new());
    transport
        .start_blocking(Arc::clone(&kept), || {})
        .expect("the first connect");
    for kbps in [0, 1_500, 0] {
        transport.set_input_rate_floor(kbps);
        assert_eq!(transport.send(&[0x47; 188]), Ok(188));
    }
    transport
        .start_blocking(Arc::clone(&next), || {})
        .expect("the next connect");
    assert_eq!(transport.send(&[0x47; 188]), Ok(188));

    let unlimited = UNLIMITED_KBPS;
    assert_eq!(*kept.floors.lock(), [unlimited, 1_500, unlimited]);
    assert!(next.floors.lock().is_empty());
}

/// A camera that returns again gets the whole time again, not what the last return left.
#[test]
fn every_return_gets_its_own_time_without_a_limit() {
    let transport = SrtTransport::srtla_feed().expect("reaper thread must spawn");
    let kept = TestSock::new();
    transport
        .start_blocking(Arc::clone(&kept), || {})
        .expect("the connect");
    transport.set_input_rate_floor(0);
    assert_eq!(transport.send(&[0x47; 188]), Ok(188));

    // Move the clock instead of waiting for the first time to run out.
    let before = Instant::now().checked_sub(INPUT_MEASURED_AFTER).unwrap();
    let began = transport.unlimited_since.lock().replace(before);
    assert!(began.is_some(), "the first send starts the time");
    assert_eq!(transport.send(&[0x47; 188]), Ok(188));
    for kbps in [1_500, 0] {
        transport.set_input_rate_floor(kbps);
        assert_eq!(transport.send(&[0x47; 188]), Ok(188));
    }

    let unlimited = UNLIMITED_KBPS;
    assert_eq!(*kept.floors.lock(), [unlimited, 0, 1_500, unlimited]);
}

/// Closing the socket under the slot stands in for a link that broke between two
/// sends: the send reports it, as it would without a floor change, and the
/// reconnect that replaces the socket applies the floor the broken one refused.
#[test]
fn a_floor_a_broken_socket_refused_reaches_the_next_connect() {
    let listeners = [Listener::bind(), Listener::bind()];
    let transport = SrtTransport::srtla_feed().expect("reaper thread must spawn");
    let cfg = |listener: &Listener| TransportConfig::loopback(listener.port).with_latency_ms(200);

    transport
        .start(&cfg(&listeners[0]))
        .expect("connect to the first listener");
    let sock = transport.live_socket().expect("a live socket after start");
    // SAFETY: the test owns this socket; the slot's own close later tolerates an
    // already-closed handle.
    unsafe { srt::close(sock) }.expect("close the live socket under the slot");
    transport.set_input_rate_floor(2_000);
    let sent = transport.send(&[0x47; 188]);
    transport
        .reconnect(&cfg(&listeners[1]), &ReconnectCancel::default())
        .expect("reconnect to the second listener");
    let applied = live_floor(&transport);
    drop(transport);
    drop(listeners);

    assert!(
        matches!(sent, Err(TransportError::Send(_))),
        "a send on a closed socket returned {sent:?}"
    );
    assert_eq!(applied, 250_000);
}

#[test]
fn a_transient_floor_refusal_retries_the_same_target_then_stops() {
    let transport = SrtTransport::srtla_feed().unwrap();
    let socket = TestSock::new();
    socket.refuses_floors.store(true, Ordering::Relaxed);
    transport.set_input_rate_floor(5_000);
    transport
        .start_blocking(Arc::clone(&socket), || {})
        .unwrap();
    socket.refuses_floors.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(transport.send(&[0x47; 188]), Ok(188));
    assert_eq!(transport.send(&[0x47; 188]), Ok(188));
    assert_eq!(*socket.floors.lock(), [5_000, 5_000]);
}

/// A floor the socket refuses costs neither the connect nor any send. A burst
/// does not retry every packet, and the next socket gets the latest target.
#[test]
fn a_refused_floor_never_stops_the_stream() {
    let transport = SrtTransport::srtla_feed().expect("reaper thread must spawn");
    let (refusing, next) = (TestSock::new(), TestSock::new());
    refusing.refuses_floors.store(true, Ordering::Relaxed);

    transport.set_input_rate_floor(5_000);
    let connected = transport.start_blocking(Arc::clone(&refusing), || {});
    transport.set_input_rate_floor(1_500);
    let sends: Vec<_> = (0..3).map(|_| transport.send(&[0x47; 188])).collect();
    transport
        .start_blocking(Arc::clone(&next), || {})
        .expect("the next connect");

    assert_eq!(connected, Ok(()));
    assert_eq!(sends, [Ok(188), Ok(188), Ok(188)]);
    assert_eq!(*refusing.floors.lock(), [5_000, 1_500]);
    assert_eq!(*next.floors.lock(), [1_500]);
}
