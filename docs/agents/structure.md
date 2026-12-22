<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## STRUCTURE

```
cerastream/
├── Cargo.toml                       # workspace (CalVer in [workspace.package])
├── crates/
│   ├── cerastream-core/             # GStreamer graph + fallbackswitch + appsink
│   │   ├── src/sources/             # source-leg builders + GstDeviceMonitor hotplug registry
│   │   └── src/liveness.rs          # frame-production liveness (zombie-encode detector)
│   ├── cerastream-hal/              # match-only encoder select
│   ├── cerastream-transport/        # Transport trait + libsrt FFI + RTMP(S) egress (ADR-0001)
│   ├── cerastream-bitrate/          # 20 ms control loop (adaptive/AIMD/fixed)
│   ├── cerastream-ipc/              # JSON-RPC/NDJSON control plane (ADR-0002)
│   │   └── tests/fixtures/ipc/      # generated conformance corpus
│   ├── cerastream-testkit/          # test-only: `skip!` for missing test dependencies
│   └── cerastream/                  # bin: wires crates → cerastream.service
│       ├── src/engine.rs            # EngineControl impl — the ≤800-LOC coordinator/facade (delegates to engine/*)
│       ├── src/engine/             # engine concern modules (one cohesive concern each; Todos 7-9 split)
│       │   ├── state.rs · types.rs          # passthrough FSM + reconnect/discontinuity pure types (Todo 7)
│       │   ├── preview.rs                    # Engine preview facade methods (WebRTC remote sessions)
│       │   ├── preview_leg.rs                # SharedPreviewLeg session/idle director (device handoff)
│       │   ├── preview_publish.rs            # appsink publishers + idle-preview pipeline builder
│       │   ├── preview_leg/capture_geometry.rs  # the configured capture geometry the idle preview follows (persisted)
│       │   ├── session.rs                    # session resolution + passthrough-build + build dispatch
│       │   ├── build.rs                      # transcode session graph assembly + program-audio branch
│       │   ├── lifecycle.rs                  # start/stop bodies + per-session control-thread spawn
│       │   ├── transport.rs                  # transport-config + reconnect arming
│       │   ├── audio.rs · network.rs         # program/silence audio + rtmp/srt ingest legs (SRT: network/srt_unit.rs, standby.rs, paced_reader.rs)
│       │   ├── capture.rs · devices.rs       # capture-leg splicing + device→InputKind wiring
│       │   ├── capture_rebind.rs             # hotplug leg reconcile tick (+ bus_error/: post-splice degrade)
│       │   ├── composition.rs                 # RK3588 two-leg plan, READY gate, live layout/secondary control
│       │   ├── encode.rs · pipeline.rs       # encode-tail + bitrate/bus loops + leg/switch wiring
│       │   ├── hardware.rs · probe.rs        # platform/codec resolve + GOP/codec probes
│       │   ├── buffering.rs                  # spool build + drain/buffering/liveness ticks
│       │   ├── catchup.rs                    # ADR-0009 bounded RAM catch-up ring
│       │   ├── egress.rs                      # ADR-0009 exclusive egress worker + bounded shutdown
│       │   └── egress_signals.rs              # SNDDATA detector, resume point, edge log
│       ├── src/run.rs              # `run --config`: control plane + engine + shutdown ordering
│       └── src/{notify,watchdog,supervise}.rs  # sd_notify + watchdog gating + simulated run loop
├── packaging/                       # Debian .deb recipe (Task 37)
│   ├── systemd/cerastream.service   # Type=notify unit (WatchdogSec=90, KillMode=process)
│   ├── postinst                     # fpm after-install: ceracoder.conf → cerastream.toml migration
│   ├── tests/killmode-helper-survival/  # hardware-free systemd probe for the KillMode contract
│   └── README.md                    # recipe doc (payload, Depends, migration contract)
├── docs/                            # ARCHITECTURE, CRATES, adr/, boot-parity, notes/
└── tests/
    ├── boot-parity.sh              # cutover gate: 6 systemd-driven checks (Task 36; generic PASS recorded)
    └── fixtures/pipelines/         # 126 READ-ONLY pipeline copies (ceracoder@67c80fe)
```

