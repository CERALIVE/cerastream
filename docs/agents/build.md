<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## BUILD

**Idle-preview cleanup owns its worker (C3).** `IdlePreviewPipeline` retains one
NULL worker and its completion receiver across timeout retries. The worker drops
its pipeline clone before acknowledgement and a completed stop joins it; an
explicit stop followed by Drop does not spawn a second worker. Replaying a stopped
pipeline re-arms cleanup, while an in-flight release refuses PLAYING. A timeout is
not a release acknowledgement: Drop still cannot cancel a native driver call and
may detach that one worker until it returns during final owner shutdown. During
normal operation the director retains one unresolved pipeline, blocks all idle
rebuilds and stream handoffs, and reaps it through `preview_idle_vanish_tick`.
Failed PLAYING builds return their graph for the same owned cleanup. Zero-budget
polling never waits on the cleanup mutex, native MSE stop or an unexited worker.
No permanently-wedged-driver or board RSS closure is claimed. Host ownership and real-WS proofs, mutation
controls, and scope limits: [`idle-preview-cleanup.md`](../notes/idle-preview-cleanup.md).

**WebRTC callback ownership (C2).** `preview/webrtc/ice.rs::WebrtcConsumer`
retains all three signal-handler IDs and its current offer promise. `detach(self)`
uses the same `Drop` cleanup as implicit drop: disconnect handlers, interrupt/drop
the promise, then pipeline NULL once every offer apply settled, waiting at most 1 s
and otherwise quarantining the PLAYING graph until the apply settles; never NULL
under an apply. New viewers are refused once 4 graphs are quarantined
(`QUARANTINE_LIMIT`). Already-admitted viewers can still add their graphs, so at
most 3 plus the configured viewer slots can accumulate (5 with the default 2
slots). Promise callbacks use weak bin refs; a new offer
interrupts its predecessor outside the mutex. Keep the IDs and cancellation owner:
NULL alone does not release callback captures while another bin owner survives.
Host regressions in `webrtc_live` cover connected/unanswered cycles and a retained
pending promise; `webrtc_ws_lifecycle` traces actual server-created bins and requires
received RTP on the connected arm; `webrtc_ws_apply` rejects or never answers the
server's offer apply. Both are explicitly selected in CI. No board or
RSS-row closure is implied; unbounded appsrc buffering is a separate follow-up.
Evidence: [`WebRTC lifecycle`](../notes/webrtc-remote-preview.md#session-callback-ownership-2026-09-18),
[bounded apply teardown](../notes/webrtc-remote-preview.md#teardown-never-closes-ice-under-an-offer-apply-and-never-waits-unboundedly-2026-12-01).

**Transport-driven bitrate is already wired [EXISTS].** For transcode sessions,
`engine/lifecycle.rs::spawn_threads` starts `engine/pipeline.rs::bitrate_loop`:
the 20 ms thread reads its local `Transport::stats()`, maps `TransportStats` to
`LinkStats`, calls `BalancerRunner::step`, and writes the HAL-resolved encoder
property. Egress's separate detector poll is NOT the only stats consumer. Do not
add a second controller or an srtla telemetry consumer to connect this path.
`LiveBitrateBounds` remains the single atomic floor/ceiling pair. ACK-only totals
are not exposed by `TransportStats`; its peer-feedback field combines ACKs and
NAKs. `LinkStats.ack_total` stays explicitly unused/zero, not that aggregate.
Host seam tests cover pressure, upward recovery and live bounds against the real
x264 encoder property. They do not establish hardware throughput or SRTLA tuning:
see [`docs/notes/transport-bitrate-feedback.md`](../notes/transport-bitrate-feedback.md).

```bash
cargo build
cargo nextest run --all          # PRIMARY runner — unit tests + fixture integrity guard
cargo test --all                 # FALLBACK runner (also runs doctests; nextest does not)
cargo clippy -- -D warnings
cargo fmt --check
scripts/check_unwrap_audit.sh  # no production `.unwrap()`; cfg(test)-aware
cd bindings/typescript && bun install && bun run lint && bun run typecheck && bun test && bun run build
```

The npm-published TypeScript bindings pin Bun **1.4.4** in `packageManager`; use that
runtime locally and in CI. `@types/bun` follows the same **1.4.4** runtime pin,
preserving the package's existing caret range style.

**Test runner: cargo-nextest (Task 24).** `cargo nextest run --all` is the primary
test runner; it executes each test in its own process and schedules all test
binaries in parallel, cutting the local suite ~73s → ~27s (PR-fast mode, measured
before/after in the local run ledger).
Config lives in [`.config/nextest.toml`](../../.config/nextest.toml): the timing-sensitive
engine-lifecycle soaks (`e2e_stream`, `store_and_forward`, `crash_restart`,
`concurrent_start`, `notify_integration`) are pinned to a single-threaded
`serial-integration` test-group and retried under CI load. `meter_sidecar_live`
shares the group because ALSA provider probes can omit an owned PCM.
`restart_completeness` also stays in the serial group, with zero retries, but
gives its engines a private GStreamer registry and an isolated PipeWire runtime.
With `CERASTREAM_RUN_REAL_PIPEWIRE=required` and the fixture tools and provider
installed, it compares the exact `cs-silent` ID across restart. Otherwise it
runs the same checks against an empty runtime, not the desktop daemon.
The restart test waits for the SRT receiver's PLAYING message before booting
the replacement, queues the READY snapshot and START together, then samples
again after STOP. On the private graph it subscribes to device events before
adding a temporary source with `pw-cli`, checks the exact augmented registry,
and waits for the committed removal before comparing to READY. The empty
runtime has no source producer; it requires completed initial enumeration or
an unavailable monitor before comparing the empty lists. `pw-cli` is part of
the fixture prerequisites because the test uses it to observe committed
registry changes after STOP. The Linux integration harnesses use pidfds to
bound child exit waits, with a bounded SIGKILL/reap path if pidfd setup fails.
Everything else runs parallel. The run set matches `cargo test --all`, which
is kept as the documented fallback runner — install
nextest with `cargo install cargo-nextest --locked` (or `cargo binstall
cargo-nextest`). nextest does **not** run doctests, so `cargo test --doc --all`
remains the doctest path (CI runs it as a separate step; cerastream currently has
none).

The WebRTC remote-preview tier (Task 30 + Todo 15/ADR-0006) is behind the non-default
`webrtc` feature, which adds the live `webrtcbin` media path (gst-plugins-bad + libnice
+ dtls/srtp). The signaling FSM, session cap, and ICE-failure path are pure and run
under the default features; the `webrtcbin`↔FSM↔WS driver (`preview/webrtc/ws.rs`) and
the real offer/answer + host-only ICE tests are feature-gated. The feature ships **on**
in the release `.deb` (`--features webrtc`, ADR-0006 §7); the default dev/CI gate stays
hermetic (no `gstreamer-webrtc`/`-sdp` dev libs required). Build/lint/test with it on:

```bash
cargo build  -p cerastream-core --features webrtc
cargo clippy -p cerastream-core --features webrtc --all-targets -- -D warnings
cargo nextest run -p cerastream-core --features webrtc   # webrtc_live/preview_ws SKIP if webrtcbin absent
```

Signaling rides the **preview WebSocket** (`preview/webrtc/ws.rs`) with the
`webrtc-offer/answer/ice/connected/failed` frames + `preview-error:rejected-limit`
(ADR-0006 §2); the JSON-RPC `preview-session` `Signal`/`Webrtc` scaffolding is retained
frozen but superseded. **ICE is host-candidate-only — NO STUN, NO TURN** (ADR-0006 §5):
`StunConfig::default()` and `PreviewConfig::default().stun_server` are both `None`; an
explicit STUN URI stays possible via config but is never a default and never shipped on.

The native RIST simple-profile egress (librist FFI) is behind the non-default `rist`
feature on `cerastream-transport` (forwarded by the `cerastream` bin's `rist`
feature). The default gate never links librist; build/lint/test the RIST path with
the feature on (requires `librist-dev`, SONAME `librist.so.4`):

```bash
cargo build  -p cerastream            --features rist          # links librist into the bin
cargo clippy -p cerastream-transport  --features rist --all-targets -- -D warnings
cargo test   -p cerastream-transport  --features rist          # sender↔receiver loopback round-trip
```

Stock camera discovery requires the target suite's unmodified
`gstreamer1.0-plugins-good`. See [camera discovery](video-discovery.md) for
startup, worker bounds, and qualification limits.
