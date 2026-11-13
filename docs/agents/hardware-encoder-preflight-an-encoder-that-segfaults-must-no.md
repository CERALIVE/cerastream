<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## HARDWARE-ENCODER PREFLIGHT (an encoder that segfaults must not take the engine, 2026-08-14) [EXISTS]

`crates/cerastream/src/engine/encoder_probe.rs` (parent) +
`crates/cerastream/src/probe_encoder.rs` (the `probe-encoder` child subcommand).

**The state.** A hardware encoder is a thin GStreamer wrapper over a vendor C
library talking to a kernel driver, and the two can disagree about the
configuration they exchange. Asked for **4K59.94 H.265 — the RK3588 platform
DEFAULT codec** — a Rock 5B+ answers:

```
h265e_api:      h265e_proc_prep_cfg MPP_ENC_SET_PREP_CFG w:h [3840:2160]
mpp_serivce:    mpp_service_cmd_send ioctl MPP_IOC_CFG_V1 failed ret -1 errno 22
hal_h265e_v580: hal_h265e_v580_start send cmd failed 22            (x4)
hal_bufs:       hal_bufs_get_buf invalid input impl 0x… buf_idx 4
systemd[1]:     cerastream.service: Main process exited, code=killed, status=11/SEGV
```

Two stacked defects: the VEPU580 H.265 HAL rejects the configuration, and
librockchip-mpp then walks an out-of-range buffer index instead of surfacing the
rejection — turning a refused config into a **process death**.

**Why it cannot be handled in process.** A SIGSEGV is not catchable, so no
`Result`, no bus-error arm and no panic hook converts it into a typed error. The
engine dies mid-RPC, the caller gets no response at all, and systemd restarts the
unit. That is what an operator saw when they selected H.265.

**The fix is to let a CHILD die instead.** Before a transcode session is built,
`ensure_encoder_survives` re-invokes THIS binary as `cerastream probe-encoder
--platform … --codec … --resolution … --framerate …`. The child builds the
smallest graph that still reaches the real encoder's real init —
`videotestsrc → caps → <encoder> → fakesink` — runs it, and exits. The **exit
code is the answer**: `0` usable, non-zero refused, killed-by-signal crashed.
The parent turns a non-permitting verdict into `EngineError::ParamsInvalid`
naming the codec and geometry, so CeraUI can offer the other codec instead of
watching the service restart.

Five properties, each regression-locked:

- **The probed encoder IS the session encoder.** The child lifts the encoder
  element out of the very graph `cerastream_core::graph::build` produces for that
  `(platform, codec, resolution, framerate)`, so it carries the HAL's own factory
  and pinned properties (`rc-mode`, `qp-max`, `gop`, …). Probing a bare element
  would answer for a configuration the session never uses.
- **Keyed on the full tuple, not the codec.** Whether the rejection is specific to
  4K59.94 is NOT assumed — a board that encodes 1080p H.265 happily and refuses
  4K59.94 is answered correctly without anyone knowing that in advance.
- **FAIL-OPEN on unknown.** A probe that could not be spawned or outran its 5 s
  deadline says nothing about the encoder, only about the probe. Blocking on that
  would strand a working board, so `Inconclusive` PERMITS — and is deliberately
  NOT cached, so a lost spawn race cannot permanently mask a real answer.
- **Software encoders are never probed.** `x264enc` has no vendor library or
  kernel driver to disagree with. The session plan skips encoders supplied by
  general layers, and forced x264 returns early on every platform.
- **Transcode path only.** A passthrough session never initializes an encoder, so
  the preflight sits inside the `Transcode` arm of `build_session` — hoisting it
  to the top of that function would wrongly block every passthrough start.

The verdict cache is **process-wide**, not per session: the answer is a property
of the image and the silicon, so re-probing per `start` would spend the caller's
RPC budget re-learning it.

**Hardware status: the crash-to-typed-error conversion is UNVALIDATED on a
board.** The engine-side logic is proven on a dev host (a real `probe-encoder`
child exits 0 for a usable encoder and non-zero for an absent one), but the
SIGSEGV path itself has not been re-run on a Rock since the preflight landed —
see [`docs/notes/hardware-validation.md`](../notes/hardware-validation.md).
Fixing the underlying VEPU580 H.265 rejection is MPP/kernel work outside this
repo; this makes it survivable and honest, not absent.

