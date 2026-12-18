# cerastream-bitrate

The 20 ms bitrate-control loop for cerastream. A **bit-for-bit parity port** of
ceracoder's C bitrate controller (`src/core/bitrate_control.c`,
`balancer_{adaptive,fixed,aimd}.c`, `balancer_runner.c`, `config.c`). The crate is
decoupled from libsrt: it takes a transport-agnostic `LinkStats` and emits a target
bitrate. See [`../../docs/ARCHITECTURE.md`](../../docs/ARCHITECTURE.md) §1, §5.

## Algorithms

| Balancer | Behaviour (ported from ceracoder) |
|----------|-----------------------------------|
| `adaptive` (default) | RTT + send-buffer EMA control. Increase `30 Kbps + 3.3%` every ≥500 ms when stable; light decrease `100 Kbps` every ≥200 ms; heavy decrease `100 Kbps + 10%` every ≥250 ms; emergency drop to `min` on RTT ≥ latency/3 or buffer > `bs_th3`. Packet-loss congestion at `loss_rate > 0.5`. |
| `fixed` | Emits `max_bitrate` (rounded to 100 Kbps) unconditionally. |
| `aimd` | Additive increase `50 Kbps`/500 ms; multiplicative decrease `×0.75`/200 ms; emergency drop to `min` on RTT ≥ latency/3. |

All defaults and bounds match `ceracoder.conf.example` / `config.c`
(`min 300`, `max 6000`, latency `2000`, adaptive `incr 30 / decr 100 / 500 / 200`,
aimd `incr 50 / decr_mult 0.75 / 500 / 200`, loss threshold `0.5`). Output is clamped to
`[min, max]` and floored to the nearest 100 Kbps, exactly as the C does.

## Parity contract

The arithmetic is reproduced operation-for-operation, including the `int`/`double`
truncation points and the `f64 == 0.0` first-sample sentinels, so for any input the Rust
output equals the C controller's. The eight registered cmocka cases in
ceracoder's `tests/test_balancer.c` are transcribed 1:1 in
[`tests/balancer_parity.rs`](tests/balancer_parity.rs); the file header carries the
cmocka-name → cargo-name map that proves full coverage.

### Deliberate semantic deviations

**None.** The balancer math is unchanged from ceracoder. Two structural notes that are
*not* behaviour changes:

- **`LinkStats.loss` → `pkt_loss_total` mapping.** The C controller takes
  `pkt_loss_total` and `pkt_retrans_total` separately but only ever uses their *sum*
  (`loss_delta + retrans_delta`). The transport-facing `LinkStats` exposes a single
  cumulative `loss` channel; the adapter feeds it as `pkt_loss_total` with
  `pkt_retrans_total = 0`. Because only the sum matters, this is mathematically exact.
- **Pathological-input hardening.** `LinkStats::into_balancer_input` clamps an
  out-of-`i32`-range `snd_buf`, substitutes `0.0` for non-finite `rtt`/`send_rate`, and
  treats a missing (`None`) `loss` as no new loss — each reported via a typed
  `StatsWarning`. These guards only ever fire on inputs the C never receives (it reads
  fixed-width SRT counters); on valid inputs the adapter is a pass-through.

## Tests

```bash
cargo test -p cerastream-bitrate          # 8 parity + 2 pathological + 10k-case proptest
cargo clippy -p cerastream-bitrate -- -D warnings
```

- [`tests/balancer_parity.rs`](tests/balancer_parity.rs) — the 8 transcribed cmocka cases.
- [`tests/proptest_bounds.rs`](tests/proptest_bounds.rs) — 10 000 random stat sequences;
  output is always within `[min, max]` and a 100 Kbps multiple.
- [`tests/pathological.rs`](tests/pathological.rs) — `rtt=0`, `loss=None`,
  `snd_buf=u64::MAX`: no panic, output clamped, typed warnings emitted.

## Live limits

`BalancerRunner::update_bounds` still resets the controller as in ceracoder.
For live edits, `retune` accepts the new limits in bps and clamps the internal
target before rounding. Adaptive and AIMD keep their sample history and timers.
Fixed takes the new maximum.

## Clock

Timing is timestamp-driven (millisecond stamps on `BalancerInput`). The injectable
`Clock` trait provides `MonotonicClock` for production and `ManualClock` for
deterministic timing tests; the control tick is `BITRATE_UPDATE_INTERVAL_MS = 20`.
