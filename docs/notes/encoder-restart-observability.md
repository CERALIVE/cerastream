# Encoder restart/fault observability

**Status:** host-verified; no board has run this code.

## The gap

The Rockchip MPP encoder already survives a runtime fault. A frame-submission or
packet-retrieval failure that is not MPP's own non-blocking timeout drains and
destroys the MPP context, creates and initializes a new one, and reapplies the
retained configuration — bounded to three restarts per ten seconds, after which
the element posts `GST_STREAM_ERROR_ENCODE` with `encoder restart budget
exhausted`. That contract is
[`gstreamer-rockchip` `docs/ENCODER-RUNTIME-CONTRACT.md`](https://github.com/CERALIVE/gstreamer-rockchip/blob/main/docs/ENCODER-RUNTIME-CONTRACT.md);
the element has published a read-only `encoder-restarts` counter for it since
before this work, and PR #44 added `kernel-faults` beside it for the
kernel-attributed subset.

**cerastream never read either one.** A tree-wide grep for `encoder-restarts`
returned zero matches. So a real RKVENC hardware fault on a shipped board was
recovered from and then left *no trace anywhere in the product*: the counter
advanced inside the element, the stream carried on, and nothing logged it, nothing
reported it, and nobody could tell afterwards that it had happened.

That is the difference this note is about. A mechanism that CAN detect and recover
from a fault is not the same as a product that KNOWS one occurred. The recovery
was already real — the record was missing.

The gap is not hypothetical. On 2026-09-19 a Rock 5B+ drill injected a real kernel
fault and watched `encoder-restarts` go `0 -> 1` with output resuming 509.5 ms
later, then stream a further 37.6 s clean. That counter was read by a purpose-built
harness pipeline, because the engine could not expose it.

## What ships

| Piece | Where |
|---|---|
| The watch: property probe, sampling, delta | `crates/cerastream/src/engine/encoder_health.rs` |
| Seeded at session build, held per session | `Session::encoder_health` (`engine.rs`, `engine/build.rs`) |
| Polled on the existing 2 s liveness heartbeat | `Engine::liveness_status_tick` (`engine/buffering.rs`) |
| Reported on the wire | `status.active_encode.{encoder_restarts,kernel_faults}` |
| Tests | `crates/cerastream/src/engine/tests/encoder_health.rs` |

Five decisions are worth knowing before changing any of it.

### 1. It is a POLL, and that is forced

Neither property emits `g_object_notify` — confirmed against a live element, where
`-v` reports nothing as the value changes. A signal subscription would be wired to
an edge that is never raised. Something has to ask.

### 2. It reuses the 2 s liveness heartbeat rather than adding a loop

`liveness_status_tick` already runs on the supervision loop at
`LIVENESS_HEARTBEAT_MS` and already builds the `active_encode` block these
counters ride on. Polling there means the counters are read exactly when the
status that carries them is built, so a heartbeat can never publish a value older
than its own tick, and the supervision loop gains no second timer. A restart is a
rare event measured in single digits per device-year; 2 s of latency on reporting
one is immaterial.

The read happens under `inner` alongside `active_encode()`'s existing element
reads (`pipeline.current_state()`), and the warning is emitted after the lock is
released — the same shape the publish already had. This is a property read, not
the bounded GStreamer probe the engine's anti-pattern list keeps out of the mutex.

### 3. Only an INCREASE is reported

The absolute value starts at `0` and means nothing alone. A reader that alerted on
"non-zero" would be silent for the one sample that matters and then shout on every
tick forever afterwards. The comparison is always against this element's own
previous sample, and a counter that goes backwards is not a restart.

The baseline is taken at session build, against the freshly realized element.
Seeding on the first *tick* instead would swallow a restart in the window between
the graph reaching PLAYING and the first heartbeat — the startup window in which a
misconfigured encoder is most likely to fault.

### 4. Absence is a first-class answer, never a zero

A passthrough session has no encoder, a software encoder (`x264enc`) has no such
property, and a Rockchip plugin predating either counter exposes none. All three
report the wire field ABSENT. `Some(0)` is the positive claim "this encoder was
asked and has not restarted".

`property::<u64>` panics on a missing name and on a type mismatch, and the element
comes from a separately versioned package (`gstreamer1.0-rockchip-ceralive`) whose
property set is a runtime fact. The probe therefore checks the `ParamSpec` name,
`G_TYPE_UINT64` type and READABLE flag before reading, and a mismatch degrades to
"not watched" rather than aborting the engine.

### 5. `kernel_faults: 0` is weak evidence, and is documented as such

`kernel-faults` only counts anything when the encoder's own
`GST_MPP_FAULT_BRIDGE=1` is set, and that ships OFF. So on a normal image the
field reads `0` whether or not hardware faulted. **This work does not change that
default and must not be read as doing so.** `encoder_restarts` is the always-live
signal — it counts every restart for any cause — and `kernel_faults` is the
attribution once an operator arms the bridge. It rides along because reading a
second property costs nothing.

## The operator-facing line

```
WARN encoder-restart: mpph265enc recreated its MPP context — encoder-restarts 0 -> 1 (+1), kernel-faults 0 -> 3 (+3)
```

Greppable on `encoder-restart`, states the exact new count and the delta, and
names the element by FACTORY (`mpph265enc`) rather than by graph instance name
(`venc_bps`), which tells an operator nothing. With no `kernel-faults` property
the second half reads `unavailable` — an absent instrument is stated, never
rendered as a measured zero.

## Proof boundary

Ten host tests cover this, driving two real `GstElement` subclasses registered at
test time — one carrying both `uint64` read-only counters, one carrying only
`encoder-restarts` — so the property lookup, the type check and `property::<u64>`
all execute against real GObject machinery. Five mutations were verified RED:
reporting every read instead of only a rise, dropping the type check, reporting an
absent `kernel-faults` as a measured zero, removing the poll from the heartbeat,
and fabricating a clean zero in `active_encode`.

What that does **not** establish: no RK3588 is present in this environment (no
`/dev/mpp_service`, no `gstreamer1.0-rockchip-ceralive`), so the real
`mpph265enc` has never executed this code. That the plugin's own counter advances
on a real silicon fault is the plugin's contract, already proven by the
2026-09-19 fault-injection drill, and is not re-litigated here. The remaining
hardware step is to observe the warning line and the `status` field on a board
whose encoder actually restarts.
