# Engine concern coverage map

Date: 2026-08-28. Scope: every production Rust module below
`crates/cerastream/src/engine/`.

## Method and baseline

`cargo llvm-cov` was not initially installed. `cargo install cargo-llvm-cov
--locked` installed 0.9.0 successfully, after which the real workspace gate ran:

```text
cargo llvm-cov nextest --workspace --summary-only
Summary [90.831s] 1078 tests run: 1078 passed, 3 skipped
TOTAL: regions 89.53%; functions 87.90%; lines 90.07%
```

The pre-change inventory was 1,081 tests (1,078 runnable, 3 ignored). The
post-change inventory is 1,091 tests (1,086 runnable, 5 ignored): **+10 total,
+8 runnable**. The two new ignored tests are deliberate red reproductions of open
quality findings, not disabled regressions that used to pass. Running either with
`--ignored` fails against the current implementation; Todo 8 owns making them
green and removing `#[ignore]`.

Coverage percentages below are the pre-change line figures from that llvm-cov
run. "Failure evidence" names the behavior class, not merely a test filename.

## Module-by-module audit

| Concern module | Line coverage | Failure-path evidence / remaining gap |
|---|---:|---|
| `audio.rs` | 76.25% | Unknown switch ids, missing device audio, silence fallback and actuator loss/recovery are covered. F3's none/silence meter routing remains red. |
| `audio/preflight.rs` | 24.44% | Missing/busy ALSA is typed as `ParamsInvalid`; a new test distinguishes it from an internal error. Hardware open branches account for most uncovered lines. |
| `audio/preflight/alsa_retry.rs` | 98.39% | Exhaustion, terminal errors and retry-bound behavior are covered. |
| `audio_meter.rs` | 97.52% | Failed release/reopen, timeout, hotplug, demotion and reservation expiry are covered. New ignored red test reproduces F3: mode-none currently releases a healthy idle sidecar. |
| `audio_meter/demotion.rs` | 78.43% | Silent-candidate demotion and all-candidates-parked retry behavior are covered. |
| `audio_meter/reservation.rs` | 100.00% | Mismatched identity, expiry and teardown reservation failures are covered. |
| `buffering.rs` | 91.36% | Send/read failure, low-space drop, reconnect and interrupted drain paths are covered. |
| `build.rs` | 70.10% | Unsupported codec/graph realization, unavailable program audio and selected-leg build failures are covered through session/capture tests. Platform-only realization branches remain hardware-gated. |
| `capture.rs` | 61.17% | Unknown intent, unusable caps, unavailable decoder and selected-device failures are covered. F7 remains open: property drift can panic before a typed failure exists. |
| `capture/resolve.rs` | 87.37% | Missing device, unsupported requested family and kind-without-mode are typed failures. |
| `capture_rebind.rs` | 92.31% | Probe failure, exhausted budget, stale/degraded selection and failed rejoin are covered. F6 remains open: no out-of-lock slow-probe behavior exists to turn green yet. |
| `capture_rebind/bus_error.rs` | 96.95% | Unknown source, only-live-leg, duplicate error and unattributable error paths are covered. |
| `capture_resilience.rs` | 99.69% | No playable leg, signal-less selected leg, renumber mismatch and stale return paths are covered. |
| `capture_resilience/capture_start_policy.rs` | 100.00% | Empty, signal-less-only and selected-unplayable matrices are covered. |
| `catchup.rs` | 96.91% | Overflow/drop-oldest, blocked close, aged skip-to-live and failed-send retention are covered. |
| `change_policy.rs` | 98.51% | Frozen frames, links-down gate, missing candidate and rejected delta paths are covered. F1's producer-vs-egress counter gap remains open. |
| `config_change.rs` | 86.55% | Build/connect failure, rollback failure, timeout, busy/idle and terminal escalation are covered. |
| `config_change/mode_switch.rs` | 85.11% | Missing node, changed identity, timeout and wrong switch direction are covered. |
| `devices.rs` | 93.78% | Failed enumeration, no signal, no deliverable verdict, unsupported mode and identity collision paths are covered. |
| `devices/modes.rs` | 94.74% | Unsupported/no-signal probes preserve or remove modes according to the typed verdict. |
| `egress.rs` | 94.30% | Failed send, permanent reconnect, blocked shutdown and join timeout are covered. F8 remains the documented emergency ownership gap. |
| `egress_signals.rs` | 100.00% | Shallow/draining buffers, moving RTT and rate-limited down/up edges are covered. |
| `encode.rs` | 97.11% | Unsupported codec, missing factory/link/property and bitrate-floor paths are covered. |
| `encoder_probe.rs` | 57.48% | Crash and inconclusive outcomes were covered; a new test closes the refused-verdict branch and proves both conclusive failures deny encode. Child timeout/platform execution remains environment-dependent. |
| `hardware.rs` | 100.00% | Unknown token, unreadable probes and unsupported codec/source failures are covered. |
| `held_devices.rs` | 100.00% | Unresolvable kind, vanished non-libuvc device and stale held-record removal are covered. |
| `lifecycle.rs` | 86.31% | Concurrent/busy start, connect failure, failed meter handoff and bounded stop are covered. F3 affects its unconditional handoff call. |
| `meter_bridge.rs` | 90.29% | Empty bridge, stale post-stop level and streaming timeout/unavailable paths are covered. |
| `meter_select.rs` | 96.88% | Empty/non-audio registry and absent preference paths are covered. |
| `network.rs` | 54.07% | Raw/unknown pad rejection, disabled embedded audio, absent source elements and codec mismatch are covered. Live demux branches account for most uncovered lines. |
| `pipeline.rs` | 93.06% | Send failure, absent spool, EOS, bus error and frozen pipeline paths are covered. F1's missing producer counter and F2's min-only update remain open. |
| `preview.rs` | 17.89% | Previously mostly exercised through higher-level preview tests. New unit tests cover malformed/empty ICE, missing/default media-line handling and typed unknown/limit errors. Live WebRTC manager paths remain feature/integration covered. |
| `preview_encode.rs` | 89.12% | Missing factory, rejected property, absent capability and unattached leg fallbacks are covered. |
| `preview_leg.rs` | 88.96% | No applied source, passthrough, vanished idle device, failed build and leave-without-consumer paths are covered. |
| `preview_leg/capture_geometry.rs` | 87.65% | Missing/corrupt/unwritable persisted geometry falls back to memory and is covered. |
| `preview_publish.rs` | 89.01% | Missing source, failed state transition, post-probe bus error and unavailable publisher paths are covered. |
| `probe.rs` | 57.96% | No frames, one keyframe, overlong GOP, raw/unknown caps and unavailable decoder are covered; hardware probe realization remains environment-dependent. |
| `reload.rs` | 68.52% | Passthrough no-op and audio clamp paths are covered. New ignored red test independently reproduces F2: an inverted complete bitrate pair is accepted. Min-only live propagation remains part of the same Todo 8 fix. |
| `reporting.rs` | 100.00% | Missing encoder/pad/session and links-down gate variants are covered. F1 requires a new producer counter before its intended outage success path can pass. |
| `session.rs` | 40.85% | Invalid resolution/framerate/codec, force-passthrough rejection, build failure and encoder-preflight refusal are covered. Hardware/session realization dominates uncovered lines. |
| `state.rs` | 77.78% | Every static ineligibility and force/auto GOP failure class is covered. |
| `teardown.rs` | 97.56% | Deadline overrun and blocked egress shutdown are covered. F9's panicked `spawn_blocking` join is still incorrectly accepted and is reserved for Todo 8. |
| `transport.rs` | 90.09% | Transient/permanent start failures, exhausted reconnect and unsupported protocol are covered. |
| `types.rs` | 78.95% | Malformed/reserved TS packets were already covered. New tests cover remote reject-code preservation and every local transport failure mapping to transient `-1`. |

## New tests

Eight runnable failure/edge tests were added without changing any existing test:

- malformed, empty, defaulted and explicit ICE candidate handling;
- machine-stable remote-preview limit/unknown-session error prefixes;
- transport reconnect classification for remote rejects and all local failures;
- conclusive hardware-probe refusal for both crash and orderly reject;
- unavailable ALSA preflight remains a typed parameter error.

Two ignored red tests pin current defects for Todo 8:

```text
engine::reload::tests::inverted_partial_bitrate_bounds_are_rejected_before_session_mutation
engine::audio_meter::tests::mode_none_does_not_release_an_idle_sidecar_to_a_synthetic_program
```

They fail for the expected reasons on this commit: `reload_config_impl` returns
`Ok` for the inverted pair, and `begin_stream(None, ...)` releases the idle
sidecar. They must not be unignored until the underlying F2/F3 behavior is fixed.

## Interpretation

The percentage map and behavior audit agree with the prior architecture review:
the thin pure-policy modules are generally above 90%, while low figures cluster in
GStreamer/hardware realization modules. Raw percentage alone did not choose the
tests: the additions target machine-visible failure decisions. Open F1/F2/F3/F6/F7/
F8/F9 behavior is not papered over here; this task records or reproduces it so the
implementation follow-up can demonstrate red-to-green fixes.
