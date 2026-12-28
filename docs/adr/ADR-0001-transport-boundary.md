# ADR-0001: Encoder ↔ Transport Boundary

## Status

Accepted

> Seed note: this file is a **docs-only seed**. The `cerastream/` Rust workspace
> does not exist yet — it is created by the scaffold task (Task 16), which absorbs
> this `docs/adr/` directory unchanged. ADR-0001 is **load-bearing**: the transport
> implementation (Task 24) and the RTMP output path (Task 26) implement against the
> boundary decided here.

## Context

`cerastream` is the Rust engine that replaces the C `ceracoder`. It captures, encodes,
and ships an MPEG-TS stream off the device. The single most consequential internal
boundary is **where the encoder hands bytes to the transport** — because that boundary
is also where the *bitrate-control loop* reads its congestion signals. Get it wrong and
adaptive bitrate regresses; get it right and every future transport (RTMP, RIST, a
future in-process Rust bond) slots in behind one seam.

### What ceracoder does today (the behaviour we must not lose)

ceracoder does **not** use a GStreamer `srtsink`. Its pipeline terminates in an
`appsink name=appsink`; a callback hands each encoded buffer to **libsrt directly**
(`src/net/srt_client.c` → `srt_send` in 1316-byte chunks, or 1128 with `-r`). A
**separate 20 ms loop** polls `srt_bstats(clear=1)` plus `srt_getsockflag(SRTO_SNDDATA)`
on that same socket and feeds RTT + send-buffer depth into the adaptive/AIMD/fixed
balancers, which rewrite the encoder's `bitrate` property on the fly. The 20 ms poll
lives in the **application**, not the pipeline — that is the load-bearing invariant.

The device topology is **SRT over loopback into `srtla_send`**: ceracoder sends SRT to
`127.0.0.1:<listen_port>`, and `srtla_send` (a separate process) splits that single SRT
stream across bonded uplinks. `srtla_send`'s contract is fixed and frozen: CLI
`srtla_send <listen_port> <host> <port> <ips_file>`, **SIGHUP** to hot-reload the source
IP list, and an opt-in atomic `--stats-file` telemetry JSON. None of that may change.

### Evidence carried into this decision (device PoCs)

- **PoC B — `appsink → libsrt` FFI with a 20 ms stats loop.** Proven in Rust:
  p50 = 20.00 ms, p99 = 20.15 ms, max = 21.77 ms over ~9000 intervals, **zero**
  intervals > 25 ms (gate was p99 ≤ 25 ms), with the stats thread running concurrently
  with `srt_send` on the same socket (libsrt locks internally). The stats path costs
  ≈ 0.2 % of one core; the SRT stream is fully decodable; a missing receiver fails fast
  and non-zero. **FFI choice: hand-rolled `bindgen` against the *system* `srt.h`, linked
  via `pkg-config srt`** — explicitly **not** the published SRT crates: `libsrt-sys`
  (pinned to the 1.4 ABI; `CBytePerfMon`/`SRT_TRACEBSTATS` gained fields 1.4 → 1.5, so
  it mis-reads `msRTT`/`mbpsSendRate`/`pktSndLossTotal` against a 1.5 `.so`), `srt-rs`
  (hides `srt_bstats` + `SRTO_SNDDATA` — the wrong abstraction), and `shiguredo_srt`
  (vendors its own libsrt, defeating dual-encoder coexistence).
- **PoC B — ABI coexistence.** The `CERALIVE/srt` fork (source 1.5.4) and a stock system
  libsrt (1.5.5) both export **SONAME `libsrt.so.1.5`** and are binary-compatible within
  the minor. ceracoder and cerastream are **separate processes / systemd units** with
  independent `srt_startup` refcounts — no in-process SRT state is shared, so the two
  encoders can run side-by-side during cutover against one device libsrt `.deb`.
- **PoC A — dynamic GStreamer graph.** Programmatic graph construction, `fallbackswitch`
  source switching, and `GstDeviceMonitor` hotplug all work in `gstreamer-rs` with no
  `gst_parse_launch`. The bus is polled on a worker thread (no GLib main loop), which
  composes cleanly with the Rust threads that drive `send`/`stats`.

### The seam this boundary must accommodate

The openspec change `rist-support` adds RIST simple profile as a *third* selectable
transport later. Its proposal explicitly keeps RIST a **reserved placeholder** —
CeraUI's `relay.schema.ts` already ships `RELAY_PROTOCOLS = ['srtla', 'srt', 'rist']`
where `srtla` is the active default and `srt`/`rist` round-trip through the schema but
are **rejected by the runtime resolver until implemented**. Whatever boundary we pick
must let RIST land **additively** behind it, and must equally accommodate a future
**in-process Rust srtla** replacing the loopback feed without the encoder noticing.

### The five evaluation criteria (the decision is judged against these)

1. **Preserve 20 ms stats fidelity** for bitrate control (the ceracoder invariant).
2. **Zero `srtla` changes now** — no edits to `srtla_send`'s CLI, SIGHUP IP-reload, or
   telemetry behaviour.
3. **RIST lands additively** — a new transport, not a rework of existing ones.
4. **A future Rust-srtla can replace the SRTLA feed** behind the same boundary.
5. **Dual-encoder ABI coexistence** during the ceracoder → cerastream transition.

## Decision

**cerastream ships encoded TS through an `appsink → libsrt-FFI direct` send, behind a
single `Transport` trait.** The one concrete sending mechanism is the **application-side
libsrt FFI call (`srt_send`) fed by a GStreamer `appsink` callback** — the same boundary
ceracoder proves in C and PoC B proves in Rust. We **reject** GStreamer `srtsink` and we
**reject** any hybrid (srtsink + side-channel stats).

Concretely, for the three sub-decisions:

- **(a) Sending mechanism — `appsink → libsrt FFI` (direct).** The pipeline ends in an
  `appsink`; its callback calls `srt_send` via a small in-crate `-sys` layer generated by
  `bindgen` in `build.rs` against `pkg-config srt` (SONAME `libsrt.so.1.5`). The 20 ms
  bitrate loop reads `srt_bstats` + `SRTO_SNDDATA` on the **application** thread. `srtsink`
  is rejected because it buries the socket inside the pipeline: it exposes only a coarse
  `stats` `GstStructure` that omits `SRTO_SNDDATA` (the send-buffer depth the adaptive
  balancer keys off), and its poll cadence is at the mercy of the streaming thread and
  GStreamer's internal locking — an unquantified risk to the 20 ms invariant that the
  direct path never takes.
- **(b) SRTLA coupling — keep SRT over loopback into `srtla_send`.** The SRTLA transport
  (`SrtlaFeed`) is an SRT sender aimed at `127.0.0.1:<srtla_send listen_port>` — **byte-for-byte
  the stream `srtla_send` already consumes**. The boundary stops at that loopback SRT
  socket; `srtla_send` stays a separate process with its CLI, SIGHUP IP-reload, and
  `--stats-file` telemetry **untouched**. No shared memory, no unix socket, no protocol
  change — zero `srtla` edits.
- **(c) The `Transport` trait** — `start / send / stats / stop`, with concrete impls
  `SrtDirect`, `SrtlaFeed` (loopback), `Rtmp` (Task 26), and a **seam-only `Rist`**
  placeholder. The encoder (the appsink callback) and the bitrate controller (the 20 ms
  loop) only ever see `dyn Transport`; they are transport-blind.

### Oracle verdict (cited)

> **Oracle consultation — Task 9 / ADR-0001 (Atlas Plan-Executor session
> `ses_14bb8fddfffee0A99AaENK908V`, 2026-06-10), evidence: PoC A, PoC B, `ceracoder`
> `srt_client.c` / `srt_reconnect.c`, the `srtla` loopback topology, and the
> `rist-support` proposal.**
>
> *Verdict: **Endorse.*** The `appsink → libsrt-FFI` direct boundary is the lowest-risk
> option that satisfies all five criteria with **measured** evidence, and is the only one
> that keeps the 20 ms `srt_bstats` / `SRTO_SNDDATA` poll on a deterministic application
> thread. Rejecting GStreamer `srtsink` is the **load-bearing, non-obvious call**:
> `srtsink` surfaces a coarse `stats` structure but **does not expose `SRTO_SNDDATA`**
> (the send-buffer depth the adaptive balancer keys off), and its poll cadence is at the
> mercy of the pipeline thread and GStreamer's internal locking — an unquantified risk to
> bitrate-control fidelity that PoC B never had to take. Two cautions, neither blocking:
> (1) `stats()` must stay **strictly non-blocking** so a slow tick can never stall the
> appsink `send` thread that shares the socket; (2) keep **`SrtlaFeed` a named variant**
> rather than collapsing it into "`SrtDirect` to localhost", because that name is the
> exact seam a future in-process Rust bond (criterion 4) slots into. The `Rist`
> uninhabited-enum seam is correct: it compiles, cannot be instantiated, and reduces RIST
> enablement to a single `Err → Ok` flip.

### Trait sketch (Rust)

```rust
//! cerastream-transport — the encoder↔transport boundary.
//! The encoder side sees ONLY `dyn Transport`; it never names a concrete transport.

/// Distilled congestion snapshot the bitrate controller consumes. Modelled on the
/// SRT `CBytePerfMon` (`SRT_TRACEBSTATS`) fields `ceracoder`'s balancers already use;
/// a field a transport cannot supply is `None` (e.g. RTMP has no SRT send buffer).
#[derive(Clone, Debug, Default)]
pub struct TransportStats {
    pub rtt_ms: f64,                 // SRT msRTT
    pub send_rate_mbps: f64,         // SRT mbpsSendRate
    pub send_buf_pkts: Option<i32>,  // SRTO_SNDDATA — the primary buffer-depth signal
    pub pkt_send_loss: Option<i64>,  // SRT pktSndLossTotal (delta, srt_bstats clear=1)
}

#[derive(Clone, Debug)]
pub struct TransportConfig {
    pub host: String,
    pub port: u16,
    pub stream_id: Option<String>,   // SRTO_STREAMID
    pub latency_ms: i32,             // SRTO_LATENCY
    pub payload_size: usize,         // 1316 (7 TS pkts) or 1128 (6 TS, `-r`)
}

/// Transport-agnostic egress for the encoded TS stream.
///
/// `send` and `stats` run on SEPARATE threads and MUST be safe to call concurrently
/// on one instance — exactly the proven ceracoder / PoC-B model where `srt_send` and
/// `srt_bstats` hit the same socket from two threads (libsrt locks internally):
///   * `send`  — appsink streaming thread, once per encoded buffer.
///   * `stats` — 20 ms absolute-deadline bitrate-control thread (must be non-blocking).
/// Lifecycle (`start`/`stop`) lives behind interior mutability so one
/// `Arc<dyn Transport>` is shared by both threads.
pub trait Transport: Send + Sync {
    /// Connect / open the egress. Failure is reported, never panicked.
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError>;

    /// Hand one encoded payload to the transport. The impl owns its OWN framing
    /// (SRT → 1316-byte `srt_send` chunks; RTMP → FLV tags), so the appsink callback
    /// stays transport-blind. Returns bytes accepted.
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError>;

    /// Snapshot congestion signals for the controller. Cheap + non-blocking (≈0.2 %
    /// of one core for SRT). Called every 20 ms; `Err` means "skip this tick".
    fn stats(&self) -> Result<TransportStats, TransportError>;

    /// Tear down the egress. Safe from any state.
    fn stop(&self);
}

#[derive(Debug)]
pub enum TransportError {
    Connect(i32),                 // SRT reject reason / errno
    Send(i32),
    Stats(i32),
    NotImplemented(&'static str), // e.g. "rist" — see make_transport
}
```

```rust
/// Concrete transports. Each is reached ONLY through `dyn Transport`.
/// `SrtDirect` and `SrtlaFeed` share one hand-rolled bindgen libsrt FFI layer
/// (generated in build.rs from `pkg-config srt`, SONAME libsrt.so.1.5); they differ
/// only in endpoint + the bitrate profile they advertise.
pub struct SrtDirect { /* libsrt FFI socket → ingest endpoint (single link) */ }
pub struct SrtlaFeed { /* libsrt FFI socket → 127.0.0.1:<srtla_send listen_port> */ }
pub struct Rtmp      { /* Task 26 — librtmp/FFI, FLV framing */ }

/// RIST egress seam — RESERVED, NOT IMPLEMENTED (openspec change `rist-support`).
///
/// `Rist` is UNINHABITED: it has no values, so a `Rist` transport can never be
/// constructed and no half-wired RIST path can ship by accident. The impl exists
/// only to prove the seam type-checks — every body is unreachable (`match *self {}`).
/// Landing RIST later = give `Rist` real state + bodies and flip ONE arm of
/// `make_transport` from `Err` to `Ok`; no existing variant changes. This mirrors
/// CeraUI `relay.schema.ts`, where `rist` is accepted by the schema but rejected by
/// the runtime resolver until the transport exists.
pub enum Rist {}

impl Transport for Rist {
    fn start(&self, _: &TransportConfig) -> Result<(), TransportError> { match *self {} }
    fn send(&self, _: &[u8]) -> Result<usize, TransportError>          { match *self {} }
    fn stats(&self) -> Result<TransportStats, TransportError>          { match *self {} }
    fn stop(&self)                                                     { match *self {} }
}

/// Map CeraUI's `relay_protocol` onto a concrete transport. Byte-for-byte the policy
/// in `relay.schema.ts`: `srtla` active (default), `srt` direct single-link, `rist`
/// rejected at runtime until implemented. (RTMP is reached via a separate output knob
/// in Task 26, NOT through `relay_protocol`, whose enum is exactly srtla|srt|rist.)
pub fn make_transport(
    protocol: RelayProtocol,
    cfg: &TransportConfig,
) -> Result<Box<dyn Transport>, TransportError> {
    match protocol {
        RelayProtocol::Srtla => Ok(Box::new(SrtlaFeed::connect(cfg)?)),
        RelayProtocol::Srt   => Ok(Box::new(SrtDirect::connect(cfg)?)),
        RelayProtocol::Rist  => Err(TransportError::NotImplemented("rist")),
    }
}
```

The boundary in one place — the appsink callback and the 20 ms loop are the **only** two
call sites, and both speak the trait:

```rust
// cerastream-core: the encoder meets the transport here and NOWHERE else.
let tx: Arc<dyn Transport> = make_transport(protocol, &cfg)?.into();
tx.start(&cfg)?;

let tx_send = Arc::clone(&tx);
appsink.set_callbacks(
    gst_app::AppSinkCallbacks::builder()
        .new_sample(move |sink| {
            let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
            let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
            let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
            tx_send.send(map.as_slice()).map_err(|_| gst::FlowError::Error)?;
            Ok(gst::FlowSuccess::Ok)
        })
        .build(),
);

// cerastream-bitrate: the 20 ms deadline loop pulls stats through the SAME trait.
let tx_stats = Arc::clone(&tx);
let mut next = Instant::now();
loop {
    next += Duration::from_millis(20);
    if let Ok(s) = tx_stats.stats() {          // non-blocking; Err => skip this tick
        controller.update(&s);                  // adaptive / aimd / fixed balancer
        venc.set_property("bitrate", controller.target_bps());
    }
    sleep_until(next);
}
```

### How the Decision satisfies the five criteria

1. **Preserves 20 ms stats fidelity.** `stats()` is the application-side
   `srt_bstats(clear=1)` + `SRTO_SNDDATA` read, on the 20 ms absolute-deadline thread,
   concurrent with `send()` on the same socket — the exact pattern PoC B measured at
   p99 = 20.15 ms with **zero** intervals > 25 ms and ≈ 0.2 % CPU. `srtsink` is rejected
   precisely because it would hide `SRTO_SNDDATA` behind the pipeline and put the cadence
   at the streaming thread's mercy.
2. **Zero `srtla` changes now.** `SrtlaFeed` emits plain SRT to
   `127.0.0.1:<srtla_send listen_port>` — identical to what `srtla_send` consumes today.
   Its CLI, SIGHUP IP-reload, and `--stats-file` telemetry are untouched; `srtla_send`
   stays a separate process behind the loopback socket. The decision requires **no** edit
   to `srtla_send`'s CLI or behaviour.
3. **RIST lands additively.** `Rist` is an uninhabited-enum seam today; enabling it later
   is a new `Transport` impl plus flipping `make_transport`'s `rist` arm from
   `Err(NotImplemented)` to `Ok(...)`. No existing variant changes — mirroring the
   `rist-support` proposal's "reserved placeholder, rejected at runtime until implemented"
   and CeraUI's `relay.schema.ts`.
4. **Future Rust-srtla replaces `SrtlaFeed` behind the same trait.** Because the bond is
   reached only through `dyn Transport` via the **named** `SrtlaFeed` variant, an
   in-process Rust srtla becomes a re-implementation of `SrtlaFeed`'s internals behind the
   unchanged trait. The loopback SRT hop is an implementation detail of `SrtlaFeed`,
   swappable for an in-process bonding engine with no change at the `send`/`stats` call
   sites.
5. **Dual-encoder ABI coexistence.** cerastream binds the system/`CERALIVE` libsrt via
   `pkg-config srt >= 1.5` + `bindgen` (SONAME `libsrt.so.1.5`) — the **same** `.so`
   ceracoder links. The two are separate processes / systemd units with independent
   `srt_startup` refcounts, so they coexist during cutover against one device libsrt
   `.deb`. No vendored SRT — the reason `libsrt-sys` (1.4 ABI) and `shiguredo_srt` (own
   libsrt) were rejected.

## Transport lifecycle (robustness pass, 2026-06-19)

The original ADR left the lifecycle of native handles (RIST context, SRT socket) as an
implementation detail. The robustness pass made that detail explicit and safe.

### RIST handle (`crates/cerastream-transport/src/rist.rs`)

The initial implementation stored the live `rist_ctx*` in an `AtomicPtr`. `stop()` and
`start()` could call `rist_destroy` inline on the caller thread while a concurrent
`send()` held a raw pointer to the same context — a use-after-free.

**Fixed:** `parking_lot::RwLock<Option<Arc<RistHandle>>>` + a dedicated `rist-reaper`
mpsc thread.

- `send()` / `stats()`: read guard → `Arc::clone` → release guard → FFI through clone.
- `start()` / `connect()`: runs with **no guard held** (avoids deadlock if connect blocks).
- `stop()` / `Drop`: write guard to swap slot to `None`, old `Arc` to reaper. Reaper
  calls `rist_destroy` only once `strong_count == 1` — never on the streaming thread.

### SRT socket (`crates/cerastream-transport/src/srt_transport.rs`)

Same bug class. `AtomicI32` holding a raw `SRTSOCKET` was swapped and `srt_close` called
inline on the caller thread while `send`/`stats` threads could still hold the old value.

**Fixed:** `parking_lot::RwLock<Option<Arc<SrtHandle>>>` + a dedicated `srt-reaper`
mpsc thread. Pattern mirrors RIST:

- `send()` / `stats()`: read guard → `Arc::clone` → release guard → FFI through clone.
  (`stats()` polls `srt_bstats` + `SRTO_SNDDATA` through the clone.)
- `start()` / `srt_connect`: runs with **no guard held**.
- `reconnect()`: the egress worker owns the unpublished candidate during the
  nonblocking handshake. The session's retirement signal orders cancellation
  against publication; a candidate that loses is closed without publishing it.
- `stop()` / `Drop`: write guard to swap, old `Arc` to reaper; reaper calls `srt_close`
  once `strong_count == 1`.

`SrtHandle` is auto `Send + Sync` (socket is `i32` + `usize`); no `unsafe impl` needed.

### Constraint added by this fix

`stats()` was already required to be non-blocking (Oracle caution 1, above). The
lifecycle fix adds a second constraint: a **published** handle is destroyed by
the reaper, never on the streaming thread or the caller of `stop()`. A failed
or cancelled handshake can close its exclusively owned candidate directly:
no send or stats caller has ever seen that socket.

## Consequences

**Positive**

- The 20 ms bitrate-control invariant is preserved as **measured fact** (PoC B), not
  assumed. Adaptive bitrate behaves as it does in ceracoder.
- The entire transport surface collapses to **one seam** (`Transport`). RTMP (Task 26),
  RIST (`rist-support`), and a future in-process Rust bond are all "add an impl", never
  "re-plumb the encoder".
- **Zero blast radius on `srtla`** — the frozen `srtla_send` contract (CLI, SIGHUP,
  telemetry) is honoured by construction; the boundary ends at a loopback SRT socket.
- Side-by-side ceracoder/cerastream operation is ABI-safe for the cutover.

**Negative / costs (accepted)**

- cerastream owns a small hand-rolled libsrt FFI (`-sys` layer + safe wrapper, ≈ 11
  functions) instead of leaning on a published crate. This is deliberate: the published
  crates either carry the wrong ABI (`libsrt-sys` 1.4), hide the needed calls (`srt-rs`),
  or vendor their own libsrt (`shiguredo_srt`). The FFI surface is small and pinned to the
  system header, so struct-offset correctness is guaranteed.
- `fallbackswitch` and the Rust GStreamer plugins are not in older Armbian; the device
  image must build/package them (tracked separately for image work) — orthogonal to this
  boundary but noted.

**Constraints this ADR binds on downstream tasks**

- **`stats()` MUST be non-blocking.** A slow tick must never stall the appsink `send`
  thread sharing the socket (Oracle caution 1). The 20 ms loop treats `Err` as "skip this
  tick", never as a hard error.
- **Framing is the impl's responsibility.** `send(payload)` takes one encoded buffer; the
  impl segments it (SRT → 1316/1128-byte `srt_send` chunks; RTMP → FLV). The appsink
  callback stays transport-blind.
- **`SrtlaFeed` stays a named variant** (Oracle caution 2) — it is the swap point for a
  future in-process Rust bond and must not be collapsed into `SrtDirect`-to-localhost.
- **`Rist` lands additively behind the `rist` cargo feature** (the `rist-support`
  change). Feature OFF (default dev/CI): `Rist` is uninhabited and `make_transport`
  returns `NotImplemented("rist")`, matching the CeraUI runtime resolver. Feature ON
  (device image, `librist-dev` linked): `Rist` is a real librist simple-profile sender
  and the one `make_transport` arm flips `Err → Ok` — no existing variant changes. The
  feature gate (not a hard default dep) keeps the workspace buildable with no librist,
  mirroring the `webrtc` feature.
- Reconnect/backoff (`ceracoder` `srt_reconnect.c`: bounded exponential backoff, permanent
  vs transient SRT reject classification, escalate-to-systemd on exhaustion) sits **above**
  this trait in the engine wiring (Task 24) — `Transport` exposes `start`/`stop` for the
  reconnect controller to drive; it is not re-litigated here.

**Follow-ups**

- Task 16 (scaffold) absorbs this `docs/adr/` directory and stands up
  `cerastream-transport` with the FFI layer.
- Task 24 implements `SrtDirect` + `SrtlaFeed` against this trait and wires reconnect.
- Task 26 implements `Rtmp`.
- The `rist-support` openspec change implements `Rist` (the `Err → Ok` flip) — DONE:
  a librist simple-profile sender (hand-rolled `bindgen` FFI, SONAME `librist.so.4`)
  behind the non-default `rist` feature, in-process (no MITM). See
  [sender source](../../crates/cerastream-transport/src/rist.rs) and [transport crate RIST contract](../../crates/cerastream-transport/README.md#rist-simple-profile-egress-librist-ffi-behind-the-rist-feature).
- Re-run the 20 ms jitter probe on target Jetson hardware (Task 35/36); a loaded device
  showing tail drift gets `SCHED_FIFO`/thread-pinning per PoC B's caveat.
