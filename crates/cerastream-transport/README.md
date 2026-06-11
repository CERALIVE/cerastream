# cerastream-transport

The encoder ↔ transport boundary for cerastream (ADR-0001). One [`Transport`]
trait, one concrete `appsink → libsrt FFI` egress, and the in-process reconnect
state machine that drives it. The encoder (the appsink callback) and the 20 ms
bitrate loop only ever see `dyn Transport`; they never name a concrete transport.

See [`../../docs/adr/ADR-0001-transport-boundary.md`](../../docs/adr/ADR-0001-transport-boundary.md)
for the decision this crate implements.

## The `Transport` trait

```rust
pub trait Transport: Send + Sync {
    fn start(&self, cfg: &TransportConfig) -> Result<(), TransportError>;
    fn send(&self, payload: &[u8]) -> Result<usize, TransportError>;
    fn stats(&self) -> Result<TransportStats, TransportError>;
    fn stop(&self);
}
```

`send` and `stats` run on **separate threads** and are safe to call concurrently
on one instance — the proven ceracoder / PoC-B model where `srt_send` and
`srt_bstats` hit the same socket from two threads (libsrt locks internally).
`stats()` is non-blocking; the 20 ms loop treats `Err` as "skip this tick".

| Concrete transport | Reached via | Status |
|--------------------|-------------|--------|
| `SrtTransport` (`SrtRole::Direct`) | `relay_protocol = srt` | SRT direct single-link |
| `SrtTransport` (`SrtRole::SrtlaFeed`) | `relay_protocol = srtla` (default) | SRT over loopback into `srtla_send` |
| `Rtmp` | separate output knob — `make_rtmp(RtmpConfig)` (Task 26) | TS→FLV remux via `rtmp2sink`, H.264 + AAC |
| `Rist` | `relay_protocol = rist` | **uninhabited seam** — `NotImplemented("rist")` |

`make_transport(protocol)` maps CeraUI's `relay_protocol` onto a transport,
byte-for-byte the `relay.schema.ts` policy: `srtla` active, `srt` direct, `rist`
rejected at runtime until implemented. RTMP is **not** a `relay_protocol`; it is a
separate output knob reached through `make_rtmp(RtmpConfig)` (single active
transport — v1 has no parallel/multi-output fan-out).

## RTMP(S) egress (ADR-0001 §c, Task 26)

`Rtmp` remuxes the encoded MPEG-TS stream to FLV and publishes it through the
gst-plugins-bad `rtmp2sink`. `send()` pushes TS buffers into an `appsrc`; an internal
GStreamer graph does the rest:

```text
appsrc(video/mpegts) → tsdemux ┬─ queue → h264parse → flvmux ┬→ rtmp2sink
                               └─ queue → aacparse  ─────────┘
```

`rtmp2sink` owns the RTMP/RTMPS handshake and FLV-tag framing, so the appsink callback
stays transport-blind (framing is the impl's responsibility, per ADR-0001). An
`rtmps://` URL selects TLS. `Rtmp::mock()` swaps `rtmp2sink` for a `fakesink`, exercising
the identical demux/remux graph with no network (used by the conformance + remux tests).

RTMP rides TCP and exposes none of SRT's `CBytePerfMon` fields, so `stats()` reports a
lock-free egress-rate estimate only (`send_buf_pkts`/`pkt_send_loss` are `None`).

**Codec limitation (honest):** RTMP carries an FLV stream, whose standardised codecs are
**H.264 + AAC**. There is no portable way to carry **H.265/HEVC** over plain RTMP (the
"enhanced RTMP" HEVC extensions are not universally accepted by ingest servers), so RTMP
egress is H.264 + AAC only — no H.265-over-RTMP hack. H.265 egress stays on SRT/SRTLA.

## libsrt FFI (ADR-0001 §a, PoC B)

The egress is `appsink → libsrt` direct, **not** a GStreamer `srtsink`. The FFI is
hand-rolled with `bindgen` in [`build.rs`](build.rs) against the **system** header
(`pkg-config srt`, SONAME `libsrt.so.1.5`) — not a published SRT crate, so the
`SRT_TRACEBSTATS` (`CBytePerfMon`) layout always matches the runtime ABI. The
generated bindings live in the private `ffi` module; only `src/srt.rs` wraps them.

`SrtTransport::start` replicates ceracoder's `srt_client.c` exactly: `SRTO_MAXBW=0`,
`SRTO_OHEADBW=20`, `SRTO_LATENCY`, `SRTO_STREAMID` (when set), `SRTO_RETRANSMITALGO=1`,
then `srt_connect`. `send` segments the payload into `srt_send` chunks (1316 full /
1128 reduced — ceracoder's `-r`). `stats` reads `srt_bstats(clear=1)` + the
`SRTO_SNDDATA` send-buffer depth into [`TransportStats`].

> `srt_startup` is called once per process and `srt_cleanup` is registered via
> `atexit` — libsrt spawns a background GC thread, and exiting without joining it
> (via `srt_cleanup`) faults. Do not remove the `atexit` registration.

## Reconnect (ADR-0005, ported from `srt_reconnect.c`)

The reconnect policy sits **above** the trait: the engine drives `stop`/`start`
between backoffs. [`ReconnectController`] is a faithful port of ceracoder's
`srt_reconnect.c` — exponential backoff (1s → 2s → … capped at 30s), a bounded
attempt window that escalates to systemd (`Restart=on-failure`) on exhaustion, and
permanent-vs-transient SRT reject classification ([`reason_is_permanent`]).
[`drive_reconnect`] layers an injectable [`Clock`] on top so backoff *timing* is
assertable without real sleeps.

## Tests

```bash
cargo test -p cerastream-transport          # default gate (no external tools/network)
cargo clippy -p cerastream-transport -- -D warnings
```

| Suite | What |
|-------|------|
| [`tests/reconnect.rs`](tests/reconnect.rs) | The 8 cmocka cases from `ceracoder/tests/test_reconnect.c` transcribed 1:1 (name-map in the file header) + 3 injectable-clock driver cases. |
| [`tests/rist_seam.rs`](tests/rist_seam.rs) | RIST is typed-`Unsupported` at runtime **and** uninhabited at compile time (`tests/ui/rist_construct.rs`, trybuild). |
| [`tests/trait_object.rs`](tests/trait_object.rs) | `SrtTransport` ↔ mock are interchangeable behind `dyn Transport`; `Arc<dyn Transport>` is shared by the send + stats threads. |
| [`tests/rtmp_conformance.rs`](tests/rtmp_conformance.rs) | The SAME trait-conformance suite the SRT transports satisfy, run against `Rtmp` — proves RTMP is pluggable behind `dyn Transport`. `Rtmp::mock()` drives the full start→send→stats→stop lifecycle. |
| [`tests/rtmp_remux.rs`](tests/rtmp_remux.rs) | Headless: a REAL H.264 MPEG-TS (synthesized in-process) remuxes through `Rtmp::mock()`'s `tsdemux→flvmux→fakesink` graph with every buffer accepted (network-free). |
| `src/srt_transport.rs` (unit) | In-process real-FFI loopback: send + 20 ms stats concurrently. |

[`tests/check-gst-plugins.sh`](tests/check-gst-plugins.sh) is the GStreamer element
availability gate: it prints a per-element table and fails **closed** if any required
element (the RTMP-egress remux chain + `fallbackswitch`) is missing, naming every gap.
Report-only rows (SRT-ingest `srtsrc`, platform video encoders, AAC encoders) are the
availability matrix feeding the device image's per-platform `.deb` `Depends`.

```bash
tests/check-gst-plugins.sh                       # exit 0 when required elements present
GST_PLUGIN_SYSTEM_PATH= tests/check-gst-plugins.sh  # fail-closed: non-zero, lists all missing
```

The RTMP end-to-end (30 s TS → local RTMP server → playable FLV) is driven by the
`rtmp-publish` example against an `ffmpeg -listen` RTMP server:

```bash
cargo run -p cerastream-transport --example rtmp-publish -- <ts-file> <rtmp-url>
```

Two heavier checks are `#[ignore]`d (load-sensitive / external tools) and run for
evidence:

```bash
# Strict in-process cadence — p99 wake-to-wake <= 25 ms (tool-free):
cargo test -p cerastream-transport cadence_p99 -- --ignored --nocapture

# 60 s loopback into srt-live-transmit, ffprobe-clean + p99 <= 25 ms
# (needs ffmpeg/ffprobe/srt-live-transmit):
cargo test -p cerastream-transport --test loopback -- --ignored --nocapture
```

## Constraints (do not regress)

- **No GStreamer `srtsink`** — egress is `appsink → libsrt FFI` only (ADR-0001 §a).
- **`SrtlaFeed` stays a named role** — it is the swap point for a future in-process
  Rust bond; don't collapse it into `SrtDirect`-to-localhost (ADR-0001 Oracle caution).
- **`Rist` stays uninhabited** until the `rist-support` change implements it; enabling
  RIST is a new `Transport` impl plus flipping the one `make_transport` arm.
- **No second/vendored libsrt** — bind the system `pkg-config srt >= 1.5` so cerastream
  and ceracoder share one ABI-compatible `libsrt.so.1.5` during cutover.
- **No H.265-over-RTMP** — RTMP carries FLV (H.264 + AAC); don't attempt the
  non-portable "enhanced RTMP" HEVC extensions. H.265 egress stays on SRT/SRTLA.
- **RTMP egress uses `rtmp2sink` (gst-plugins-bad), never a Rust RTMP stack** — the
  remux/handshake/framing all live in GStreamer; `Rtmp` only feeds the `appsrc`.
