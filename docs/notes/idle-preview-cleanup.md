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

## Ownership contract

The idle pipeline now records `Active`, `InFlight { done, worker }`, or
`Finished(result)` behind its existing dependency's `parking_lot::Mutex`:

- One bounded NULL request per active cycle. Timeout keeps that request.
- The worker explicitly releases its pipeline clone before sending the result.
- Completion joins the worker, including thread-local destruction, before returning
  its verdict. Failure/disconnection/panic cannot become a successful handoff.
- Synchronous `stop` records completion too, or waits for the existing worker.
  Drop after a completed stop starts no worker.
- `play` re-arms a completed cycle and refuses an in-flight NULL operation.

The capture/encoder handoff still requires `true`. The timeout bounds waiting for
the NULL operation, **not arbitrary native cleanup**: mutex contention, the
pre-existing synchronous MSE stop, and native thread-local destruction are not
cancellable. Drop retains the three-second wait; if the native call remains stuck,
it detaches at most the one existing worker for that pipeline. Its reference can
remain indefinitely if the driver never returns. This patch does not promise zero
retention on that path or prevent independent future graphs from being constructed
after a timed-out owner has been discarded. Solving that requires a separate
director-level quarantine/recovery policy or process isolation, not an unbounded
join on the supervision thread.

The MSE implementation, audio sidecars, capture drivers, WebRTC consumer, preview
debounce and encoder choices are unchanged. No board was accessed.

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
