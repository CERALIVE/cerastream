# Idle-preview cleanup ownership (C3)

## Mechanism

The idle director rebuilds its capture/encode pipeline when a consumer activates
after the last consumer's debounce has torn it down. Previously,
`IdlePreviewPipeline::stop_bounded` cloned the pipeline into a newly spawned OS
thread and immediately discarded the `JoinHandle`. Its channel sent a NULL-state
result before the closure dropped that clone. Receiving the result was therefore
neither a reference-release barrier nor a thread join. A timeout dropped the
receiver without cancelling the thread. Every retry, including the implicit Drop
after an explicit stop, could add another worker holding the same graph.

This was **conditional retention**, not an observed permanent leak on an ordinary
host pipeline. The clone already dropped when the original worker eventually
returned; a missing JoinHandle does not itself leak a terminated OS thread.

## Pipeline ownership contract

The idle pipeline now records `Active`, `InFlight { done, worker }`, or
`Finished(result)` behind its existing dependency's `parking_lot::Mutex`:

- One bounded NULL request per active cycle. Timeout keeps that request.
- The worker explicitly releases its pipeline clone before sending the result.
- Completion joins the worker, including thread-local destruction, before returning
  its verdict. Failure/disconnection/panic cannot become a successful handoff.
- Synchronous `stop` records completion too, or waits for the existing worker.
  Drop after a completed stop starts no worker.
- `play` re-arms a completed cycle and refuses an in-flight NULL operation.

The capture/encoder handoff still requires `true`. A nonzero timeout bounds the
channel wait, **not arbitrary native cleanup**: cleanup-lock contention and native
thread-local destruction during the final join remain non-cancellable. MSE stop
now runs on the same retained worker, inside the caller's wait budget. A zero
budget is a nonblocking start/poll: `try_lock`, no native teardown inline, and no
join until `JoinHandle::is_finished()` confirms thread exit.

Drop retains the three-second wait; an owner destroyed during process shutdown can
still detach its one worker if the native call never returns. During engine
operation the director no longer destroys unresolved owners, as described below.

The MSE graph, audio sidecars, capture drivers, WebRTC consumer, preview debounce
and encoder choices are unchanged. No board was accessed.

## Director quarantine (2026-09-21)

The C3 fix bounded workers **per pipeline**, not the number of replacement
pipelines. The director still discarded timed-out wrappers in `enter_session` and
`release_vanished_idle`. Start failure calls `leave_session`, which could build a
replacement immediately. If replacement capture refused a busy device instead,
the next start saw no idle wrapper and falsely accepted the capture handoff.

The director now retains one retiring pipeline in its locked state. The fence is
installed before a bounded waiter releases the state lock. Every idle retirement
(handoff, vanish, last consumer, source change) uses it. A realized graph whose
PLAYING probe fails is returned to the director as `CleanupRequired`, never dropped
by the builder. While release is unresolved:

- no replacement idle graph is built, even for a different source ID, because the
  hardware encoder is shared;
- every stream-start retry returns the existing `preview-encoder-busy` refusal;
- idle preview requests return the existing `device-busy` reason;
- `leave_session` cannot erase the fence or re-arm capture over it;
- the existing `preview_idle_vanish_tick` polls completion on the supervision loop
  (normally 200 ms), even if no live idle pipeline remains. It reclaims completed
  cleanup without automatically retrying builds; the next ordinary demand can build.

This is a global **one unresolved idle graph per director** bound, not a growing
list keyed by possibly-changing device IDs. A finished-but-failed NULL verdict or
panicked worker stays fenced; absence of a worker is not proof of device release.
There is no forced cancellation or claim to repair a wedged native driver. A
permanent wedge requires service restart; merely slow successful cleanup clears
the fence automatically. Normal healthy stop/build behavior is unchanged.

### Reproduction and reachability

Host reproduction uses the actual `SharedPreviewLeg`, `IdlePreviewPipeline`, and
GStreamer task-stop/join. A synthetic source's appsink callback holds a real UDP
socket and blocks on a test-controlled channel. Three failed-start rollbacks on
the old director retained **2 → 3 → 4 pipelines and sockets**; streaming threads
`videotestsrc*:s` were observed in `__futex_wait`. Vanish/re-dial reproduced the same
growth. Caller plus Drop waited six seconds per retirement. With the fence both
sequences retain exactly one pipeline/socket; 300 changing-ID redials and presence
polls cannot create a replacement. Gates are released during fixture cleanup and
every pipeline must finalize, including on the baseline failure arm.

The idle path selects video devices and builds V4L2 HDMI/raw/MJPEG or userspace
libuvc capture, decode/conversion and encode; it does **not** open the meter's
errored PipeWire HDMI audio node. Therefore this is not evidence that the audio
incident's trigger also wedges idle preview. It is a reachable production
ownership defect **conditional on an idle graph's native teardown not returning**,
host-proven with that condition injected, not a demonstrated spontaneous board
hang. Sustained growth needs repeated build opportunities (operator starts,
redials or device churn); an untouched idle engine is not on the meter's automatic
demotion/retry cadence. Capture exclusivity can stop additional successful opens,
but cannot supply the missing release acknowledgement or globally bound failed
partial graphs. No fixed per-graph byte/fd cost or production occurrence rate is
claimed from this synthetic fixture.

Tests: `engine::preview_leg::retirement_tests` (resource bound, retry fail-closed,
late recovery, source changes, concurrent vanish, failed builds and actual
`Engine::start` rollback), `preview_publish::tests::failed_play_returns_*`, and
`preview::idle::live::polling_tests` (independent mutex/MSE/join nonblocking checks).
The existing C3 and real-WebSocket lifecycle tests remain unchanged.

## Failing-first host evidence

Base: `f428081a90a7e59b2494d2abd6afce9fe3bc22bf` (C2 merged).
Host: Rust 1.97.1, GStreamer 1.28.7. No warm-up cycles excluded; reference and
worker-lifetime counts decide the result, not RSS.

| Scenario | Original implementation | Fixed |
|---|---|---|
| 20 real NULL transitions, thread-exit observer | 20/20 acknowledgements with worker still alive | 0/20; completed worker joined |
| 20 held NULL transitions, three timeout retries each | +3 pipeline refs on every cycle | +0 on every cycle |
| After releasing the held transition and finishing the cycle | all pipelines eventually finalize | all pipelines finalize |
| 20 real PreviewServer/WebSocket consumer cycles | not claimed as a spontaneous baseline leak | exactly 20 fresh pipelines; zero retained after each Drop |

The first fixture installs a bounded thread-local exit probe from a real bus
callback to widen the unjoined-worker window. The second holds a real pipeline's
NULL-state bus callback while retrying; it does not replace `set_state` with a
fake. Both release their gates and await cleanup even on a failing assertion.
The final first fixture alternates implicit Drop and explicit stop followed by
Drop. A separate 20-cycle replay case prevents a stale `Finished` verdict.

The WS fixture uses the production server and idle-pipeline type with a test
`LegControl` and publisher, not the engine's private director/builder. It builds
the actual idle-preview graph using `videotestsrc` and `x264enc`, requires decoder
config, a keyframe and at least 30 access units on each real socket, and records
one weak pipeline reference per activation. It uses a 50 ms teardown debounce;
the production two-second debounce is unchanged. This does not exercise v4l2,
RK3588 plugins or the MSE sidecar.

## Causal controls and commands

Reintroducing the original `stop_bounded` body after the fix fails both 20-cycle
ownership tests again: 20 unjoined cycles and +3 references per retry cycle.
Replacing the WS fixture's `drop(pipeline)` with `mem::forget(pipeline)` fails its
first cycle with `observed=1 retained=1`. Both mutations were reverted.

```sh
cargo test -p cerastream-core --test idle_preview_cleanup -- --nocapture --test-threads=1
cargo test -p cerastream-core --test idle_preview_ws_live -- --nocapture
cargo nextest run --workspace --features webrtc
cargo test --workspace --features webrtc --doc
cargo build --workspace --features webrtc
cargo clippy --workspace --all-targets --features webrtc -- -D warnings
cargo fmt --all --check
```

CI auto-discovers both default-feature integration binaries through its existing
workspace nextest command. Device GStreamer 1.26.2 and RK3588 capture qualification
remain separate. The whole-engine RSS acceptance row remains open/unattributed.
