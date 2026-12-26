<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## ANTI-PATTERNS

- **Never publish `config-change` for an internal transition.** That topic is the
  operator transaction's receipt: CeraUI's orchestrator reads it as the outcome of
  a change IT requested and reconciles its own persisted config from it. An
  engine-initiated suspend, resume, adapt, restore or safe harbor is reported as
  capture `transition`/`suspension` status on the existing `status` event and
  nowhere else; `Event::ConfigChange` is constructed nowhere in
  `internal_transition.rs`, and the matrix fails on a single one (its drain also
  fails on `broadcast::Lagged`, or the assertion is vacuous).
- **Never let an internal transition write operator intent, `KnownGood`, or the
  persisted capture geometry.** `IntentState.intended` has exactly two writer
  classes and the internal executor is not one of them; an internal start
  proposes no rollback target and does not teach the idle preview a geometry the
  operator never chose. Otherwise the next operator delta merges onto a reduced
  projection, a rollback lands on a black standby session, and the idle preview
  follows a backup camera's mode (see "…STANDBY, SUSPENSIONS, INTERNAL
  TRANSITIONS" §3).
- **Never auto-select synthetic `a`/`b`.** With no real candidate the failover
  fallback and the safe-harbor projection select `STANDBY_LEG_ID`, the black leg,
  and `rank_failover_candidates` excludes synthetic and network legs while any
  real camera remains. A colour-bars pattern on a stream that asked for a camera
  is the silent substitution the whole standby design exists to forbid; `a`/`b`
  remain operator switch targets and nothing more.
- **Never reset a recovery lane on a self-caused add.** `libuvch264src` detaches
  `uvcvideo` and the node comes back when WE release it, so the registry
  re-adds a device on every one of our own teardowns and throwaway probes. A lane
  that reset on any add refilled its fast budget on its own churn and probed
  forever; the reset is gated on a genuine ABSENT→PRESENT edge outside
  `SELF_CAUSED_ADD_WINDOW_MS` of `last_self_release`, and the diff runs on the
  raw committed registry, never the held-device union (see "…STANDBY,
  SUSPENSIONS, INTERNAL TRANSITIONS" §2).
- **Never `block_on`, and never take `lifecycle`, while holding `inner`.** `inner`
  is the short synchronous lock every tick, IPC control and watchdog read takes;
  `lifecycle` is the async mutex a `start`/`stop`/`change-config`/internal
  transition holds for up to 65 s. A `request_internal_transition` that locked
  `inner` from a caller already holding it deadlocked in the first draft; the
  request is a latest-wins slot filled under a short `inner` scope and consumed
  by a spawned task that takes `lifecycle` with `inner` released. Every
  `inner.lock()` in `internal_transition.rs` is a scope that ends before the next
  `.await`.
- **Never use a bare named GObject setter in production.** `ElementSpec` writes
  go through `graph::properties::apply_properties`; direct element/pad controls
  use `CheckedPropertyExt`. Existence is not writability: reject CONSTRUCT_ONLY
  separately from missing WRITABLE before setting, including the caps path.
  Propagate errors before acknowledging a control or committing its state.
- **Never ask the composition SECONDARY's capture for the session's exact rate.**
  Its source capsfilter is what `v4l2src` must satisfy, and it sits UPSTREAM of the
  `videorate` that exists to re-time an overlay — so a camera with no mode at that
  exact fraction answers `not-negotiated` and the PiP never opens, however open the
  leg's OUTPUT caps are. The rate is a ceiling resolved against the device's own
  ladder (see "THE SECONDARY'S SESSION RATE IS A CEILING, NOT A PIN"), and that
  ladder is judged device-wide when `CapsEntry`'s scalar width cannot spell the
  session geometry.
- **Never let an aggregator pick the program's frame size.** A `GstVideoAggregator`
  with an unconstrained src pad fixates to its pad-template MINIMUM whenever its
  pads have not negotiated yet, and on RK3588 that reaches the hardware encoder as
  a real configuration rather than an error. Pin the output; see "THE COMPOSITOR'S
  OUTPUT IS PINNED".
- **Never bring the pipeline to NULL without first flushing it with a bounded
  EOS, and never close the SRT socket without first draining `SRTO_SNDDATA`.**
  Both discard already-encoded bytes at an arbitrary offset, so the recording's
  final access unit is damaged and a decoder says so (`corrupt input packet`,
  `error while decoding MB x y`). Equally: never make those waits UNBOUNDED —
  the same unwind runs inside `teardown_bounded`'s published 5 000 ms budget, so
  one wedged capture element would turn a slow stop into a terminal config-change
  transaction (see "THE STOP TAIL").
- **Never "fix" the SRT half by setting `SRTO_LINGER`.** Its `l_linger` is
  integer SECONDS, it applies to every `srt_close` including the reconnect path
  where discarding the buffer is correct, and it waits on the very counter
  `SRTO_SNDDATA` already exposes. The explicit poll is strictly better on all
  three counts.
- **Never ask the session BUS whether EOS arrived.** `bus_loop` is the only party
  allowed to pop it; a second reader races it for the message and steals the
  audio-level tap's drain. Ask the program appsink.
- **Never measure a stop tail with a receiver you kill, or one with TSBPD on.**
  Killing `srt-live-transmit` discards its unwritten stdout buffer and a TSBPD
  receiver discards its whole play-out window at close — measured at a **1.7 s**
  shortfall at `latency=2000`. Either one manufactures exactly the symptom under
  test, and with both present the before and after arms scored identically and
  the fix looked like a no-op. Use `-a:no` and `tsbpdmode=0`.
- **Never add a program-audio branch without the `level` tap, and never assume the
  shared tail covers it.** `MeterMode::ProgramAudio` releases the idle sidecar, so a
  branch with no tap does not degrade to sidecar levels — it goes completely dark for
  the whole session, with no `unavailable` frame either. The network-embedded chain
  shipped exactly that. A new branch either routes through `build_program_audio_tail`
  or splices `audio::make_program_level()` itself, and
  `every_program_audio_shape_carries_the_meter_level_tap` gets a row for it.
- **Never gate idle-meter selection on `has_produced_level()`.** It is sticky for the
  host's lifetime, so one delivered sample exempts a proxy from every future delivery
  window — a PipeWire proxy that loses its process callbacks then meters nothing,
  forever, with no `unavailable` frame and no way back short of a service restart.
  Judge on the rolling `last_sidecar_delivery` clock (see "THE IDLE METER'S DELIVERY
  CONFIRMATION IS ROLLING").
- **Never assign or clear `AudioMeter::live` directly (`self.live = None` / a bare
  overwrite).** A `MeterSidecarPipeline` whose release timed out keeps its NULL
  transition running on a background thread that outlives the Rust struct — dropping
  it abandons that thread and its pipeline (streaming task, PipeWire stream, ~8-9
  fds) for as long as the transition takes, which for a permanently-errored capture
  node is forever. Every retirement goes through `AudioMeter::retire_live`, which
  quarantines an unreleased sidecar instead (see "A STUCK SIDECAR RELEASE IS
  QUARANTINED, NEVER ABANDONED").
- **Never let an EDID write's errno reach the RPC caller, and never publish the
  device projection before the link settles.** `VIDIOC_S_EDID`'s `-EBUSY` is the
  kernel half of the same capture-liveness rule the engine's own pre-check
  enforces, so it maps to the identical `capture-active` refusal — a caller that
  raced its own `stop` must not get a different error class for the same remedy.
  And an EDID write retrains the link, so a `list-devices` projection read before
  `settle` returns is the PRE-switch mode list: correct-looking, stale, and exactly
  what the bounded wait exists to prevent (see "HDMI-RX EDID PROFILES ARE A
  TRANSACTION").
- **Never persist an EDID choice that was not byte-verified, and never leave a
  verified write unpersisted.** Both halves are one invariant: the persisted file
  is what the next boot re-asserts, so a persisted-but-unwritten profile silently
  reverts the operator's change and a written-but-unpersisted one silently
  re-applies the old advertisement. Verify failure AND persist failure both restore
  the previous profile.
- **Never report a capture leg that failed NEGOTIATION as "no signal".** They are
  different faults with different operator actions — check the cable versus check the
  converter/format path — and collapsing them cost a full investigation on the RK3588
  v7.2 regression. Classify from the probe's bounded outcome
  (`classify_capture_probe_outcome`), never by matching a GStreamer message string,
  and never add a new `ProcessErrorCode` to carry a cause: an older binding validates
  that enum as closed and drops the whole event.
- **Never copy a capture source's quantization RANGE onto an RGB output target.**
  An input range describes what the receiver DELIVERS; an output range is a claim
  about what the converter will WRITE, and librga has no limited-range RGB
  destination — `gst_mpp_rga_color_space()` answers `IM_RGB_FULL` or `-1`. A
  limited-range BT.709 receiver therefore emitted `colorimetry=2:1:5:1` on the
  composition secondary's `BGRA` caps, `rgaconvert` refused the leg
  `not-negotiated`, and the HDMI-RX was usable as a composition PRIMARY but never
  as a SECONDARY (F2). An RGB target declares `Range0_255`; a YUV target carries
  the source range. Note that `1.14.4+ceralive.7` makes the same mistake NON-FATAL
  rather than correct — it falls back to librga's default matrix and counts
  `csc-fallback-frames` — so a green stream on a `.7` image is not evidence the
  caps are right.
- **Never treat a `transport.send` failure as the only way an outage becomes
  visible to the egress worker.** Only sessions with a disk spool pause on
  the §3.5 alarm and recheck after one second. During the pause `egress_chunk`
  cannot engage the spool. That is how a configured spool absorbed 0 bytes
  while the ring aged out nine times on a real board (see "THE SPOOL ENGAGES WHEN
  THE RING AGES OUT"). Equally: never use `CatchUpRing::skip_to_live` as the
  "would it age out" question — asking it is what destroys the backlog; ask
  `backlog_aged`.
- **Never replace a socket on alarm alone without a disk spool.** Keep
  sending until the peer's ACK + NAK count rises or a real send error
  starts reconnect. A 250 ms full-buffer timeout means retry the same
  bytes. A smaller queue can reflect late drops, not a peer response.
- **Never let an error posted after the bounded PLAYING probe go unwatched.**
  `play_bounded` classifies only its own 1.5 s window; a pipeline that dies later
  is invisible unless `watch_post_probe_errors` is still armed, and the operator
  gets a frozen preview with nothing in the log (see "IDLE PREVIEW: POST-PROBE
  ERRORS").
- **Never make the MSE synthetic timeline a fixed rate again, and never replace it
  with real-PTS passthrough.** A fixed step turns `fragment-duration` into a frame
  count and charges slow sources double the latency; real PTS reintroduce the
  non-monotonic timestamps the synthetic timeline exists to avoid. Derive the step
  from the negotiated framerate — that is the only correct axis.
- **Never let a preview consumer subscribe to the bus AFTER activating the leg**,
  and never drop the warm-rejoin config replay — the MSE tier has no
  keyframe-derived recovery path, so either mistake serves it permanent silence
  with no error frame (see "PREVIEW LATE JOINERS").
- **Never treat "a leg holds this device" as streaming-only.** The idle preview
  opens the same devices through the same libuvc path; a presence decision that
  consults only `Session::held_devices` drops the camera the operator is
  previewing right now.
- **Never build a capture source from `Overrides::default()` and call it "the
  device default".** An empty override set emits NO capsfilter
  (`sources::spec::h264_caps(None, None)` → `None`), so `libuvch264src` negotiates
  against an unconstrained `width=[1,32767]` peer and selects the camera's MAXIMUM
  mode. That is how a 720p operator got a 4K idle capture. The geometry the
  operator configured is kept in `engine/preview_leg/capture_geometry.rs` — recorded inside
  `build_session` the moment `resolve_session_encode` validates it, persisted to
  the unit's `StateDirectory` so a reboot does not forget it, and read by the idle
  builder on every build. Assert the CAPSFILTER, never just the resolved
  `InputKind`: a correct `InputKind` coexisted with 4K on hardware for a whole
  fix attempt (see "IDLE PREVIEW GEOMETRY").
- **Never rename a HAL `VideoSourceDescriptor::id` to match `SourceKind::as_str`.**
  It looks like the tidy fix for a spelling mismatch and it is a breaking wire
  change: those ids are advertised over `get-capabilities`, persisted in live
  devices' `config.json` as `pipeline`, and published in
  `@ceraui/rpc`'s `DEVICE_KIND_TO_PIPELINE_ID`, which CeraUI consumes as a
  version-pinned npm dependency. Renaming strands every already-configured device
  on an id the new engine no longer offers. Add a row to `HAL_SOURCE_ID_ALIASES`
  instead — accept both spellings engine-side (see "SOURCE-ID VOCABULARY").
- **Never add a source id to a `*_SOURCE_KINDS` table without a matching
  `ADVERTISED_SOURCE_IDS` row** — an advertised id the engine cannot accept is an
  operator-visible `unknown pipeline id` reject on start.
  `every_advertised_source_id_is_accepted_by_start` fails the build if you do.
- **Never leave a UVC `InputKind`'s `index` unset when the device carries a
  vendor:product** — `libuvch264src` selects by libuvc ordinal, not by
  `device_path`, so an unset selector opens whichever UVC device enumerated first
  and the operator streams (or fails to preview) a camera they did not pick. Build
  it with `sources::resolve_uvc_selector`, and never substitute
  `DiscoveredDevice::serial` for it (see "UVC DEVICE SELECTION").
- **Never cache a `bus:<bus>:<addr>` selector across a re-enumeration, and never
  persist one.** The kernel re-assigns `devnum` on every enumeration, so a stored
  address silently names whichever unit inherited it after a replug — a precise
  selector for the wrong camera, which the element opens without complaint.
  `resolve_uvc_selector` re-reads `/sys` at every open for exactly this reason;
  do not "optimize" it onto `DiscoveredDevice`. The one binding is the
  `UsbAttachment` discovery verified: the resolver names its address without
  re-reading `/sys`, so the engine checks `sources::attachment_stands` before each
  open it makes (the same device object at that address, of the model the record
  names) and refuses the camera once it does not. The element's own retries after a
  USB reset do not pass that check; they name the same address.
- **Never take a USB serial as a selector without proving it unique in the live
  enumeration.** Plausibility is not enough — board `192.168.78.131` has two root
  hubs both reporting `xhci-hcd.12.auto`, a string that passes every shape
  heuristic. Two devices sharing one serial disqualifies it for BOTH.
- **Never let the preview tap reach an MPP encoder without the format tap** — a `tee`
  strips the encoder's dmabuf pool, and a same-format `videoconvert` stays in
  passthrough and fixes nothing. `MPP_TAP_FORMAT` must stay different from the
  switch-normalized leg format (`leg_output_caps`), which
  `mpp_tap_format_differs_from_every_switch_normalized_leg_format` enforces
  (see "PREVIEW TEE vs. MPP ENCODER POOL").
- **Never add `program_mpp_convert`/`program_mpp_caps` to `PreviewLeg`'s gated
  element list** — they sit on the PROGRAM path, and gating them would hold a live
  program element at NULL when the preview idles.
- **Never leave `SRTO_CONNTIMEO` at libsrt's default** — 3000 ms is shorter than the
  SRTLA registration handshake and made ~half of all stream starts fail. Keep the
  `SrtlaFeed` budget above the measured registration latency and below CeraUI's 10 s
  `start` RPC deadline (see "SRT CONNECT TIMEOUT").
- **Never treat a missing v4l2 node as a disconnect without asking whether THIS
  engine is holding the device.** A `UvcH264`/`UvcH265` leg detaches `uvcvideo`,
  so its `/dev/videoN` is legitimately absent for the leg's whole life; reading
  that as an unplug tore the operator's camera out of a healthy stream and badged
  it `Lost` in CeraUI. Union `Session::held_devices()` over the registry snapshot
  (`held_devices::merge_held`) at every presence decision. Equally: never widen
  that to a blanket "UVC devices are never lost" — the record is bound to the leg
  precisely so a real unplug still reports (see "LIBUVC-HELD DEVICES").
- **Never drop a capture leg without recording its loss (`StreamCameras::lose`)** —
  the lost cameras are the ONLY input to `plan_rejoins`, so a leg torn out without it is
  unrecoverable for the whole session and answers `device not found` on every switch.
  Go through `Session::degrade_capture_leg`, never a bare `teardown_capture_leg`.
- **Never bypass `bus_error::named_capture_leg_spec`** when resolving a capture-leg
  spec, and never name a capture-leg element after it has been added to a bin —
  `gst_object_set_name` fails on a parented object, so the leg would splice with an
  anonymous name and its later failures would surface raw instead of degrading
  (see "CAPTURE-LEG BUS ERRORS").
- **Never make the hardware-encoder preflight fail CLOSED.** A probe that could not
  spawn or timed out has learned nothing about the encoder — only about itself.
  Treating that as a refusal strands a perfectly good board on a codec it can
  encode. Only a child that actually died or actually refused may block an encode
  (see "HARDWARE-ENCODER PREFLIGHT").
- **Never move the encoder preflight to the top of `build_session`.** It looks like
  the tidy home for it and it silently blocks every PASSTHROUGH start — a
  passthrough session has no encoder to survive.
- **Never "simplify" the preflight into an in-process try/catch.** The failure it
  exists for is a SIGSEGV inside the streaming thread; it is not catchable, which
  is the entire reason a child process is spawned.
- **No 8th crate without written justification** in the PR description (seven is the
  ceiling — see `docs/CRATES.md`). Update `docs/CRATES.md` + `docs/ARCHITECTURE.md` §1
  if the set ever changes.
- **No GStreamer `srtsink`** — egress is `appsink → libsrt FFI` only (ADR-0001 §a).
- **No H.265-over-RTMP and no Rust RTMP stack** — RTMP egress carries FLV (H.264 + AAC
  only) and uses the gst-plugins-bad `rtmp2sink` for handshake/framing; `Rtmp` just feeds
  the `appsrc`. H.265 egress stays on SRT/SRTLA (`crates/cerastream-transport/src/rtmp.rs`).
- **No `gst_parse_launch` in production graphs** — `cerastream-core::graph` builds
  pipelines element-by-element from a typed `GraphSpec`. The only launch-string parser
  is the test-only oracle in `tests/launch/`. Reach load-bearing elements by `Role`
  (typed handles), never by the ceracoder magic element names.
- **No dynamic plugin loading in HAL** — trait objects + `match` only (learnings.md).
- **Never key a device hint on ONE provider's property namespace.** Providers describe
  the same hardware under disjoint names — GStreamer's v4l2 provider publishes
  `v4l2.device.driver`, PipeWire publishes `api.v4l2.cap.driver` — so a single-key
  lookup silently yields `None` on every host running the other provider. Reading only
  the PipeWire key shipped an RK3588 SoC HDMI-RX misclassified as `Camlink` with
  `transport: onboard`, which cost the operator the HDMI source row entirely. Add new
  hints to the candidate lists in `sources/props.rs`, and cover them with a test that
  drives the real `to_discovered` conversion — a hand-built `PlatformHints` fixture
  cannot catch a key mismatch, which is exactly why the classifier's own unit test
  stayed green while the product was broken.
- **Never give a card-less PipeWire node its own resolution branch.** A Bluetooth
  microphone is reachable because `resolve_target` treats a node's own address as an
  alias — one more pass in one function. A `bluez`-shaped branch (or a MAC parser, or a
  transport classification that reads a `bluez5` hint) would put a device registry that
  already lives in CeraUI into the engine too, and the engine's whole Bluetooth position
  is that it has none. Reading `api.bluez5.address` as ONE MORE OPAQUE CANDIDATE in
  `props.rs` is the sanctioned exception and the whole of it: a value carried verbatim
  to the wire, never parsed and never decided on (see "PIPEWIRE CAPTURE IS A
  CONFIGURATION").
- **Never persist a PipeWire `object.serial`.** It is re-issued on every node creation,
  so a stored serial names whichever node inherited it after the next reconnect — the
  same trap as a cached `bus:<bus>:<addr>` UVC selector. `node_address()` is `node.name`
  only; `target_object()` may still FALL BACK to the serial for a live open.
- **Never advertise the whole `ENGINE_FEATURES` catalog unconditionally, and never gate
  a consumer on the constant.** A token whose capability depends on how the engine is
  built and configured is filtered out at request time by `advertised_features(…)`; the
  wire array is the contract. Emitting `pipewire-capture` on the ALSA arm invites a call
  the engine refuses, which is the exact failure fail-closed negotiation exists to
  prevent. Derive the availability half from `graph::audio_backend_available` rather
  than re-probing the factory, or the token and the graph builder can disagree.
- **Never accept every audio provider on the PipeWire arm.** `DeviceMonitor` enables
  all installed providers, so one physical mic can arrive as both `GstAlsaDevice`
  and `GstPipeWireDevice`. PipeWire audio projection must accept only the
  `pipewire-proplist` record; ALSA keeps its all-provider behavior and stable-card
  de-duplication. Apply the same scope to removals or an ALSA-provider event can
  evict the live PipeWire node.
- **Never report a v4l2 RANGE bound as a device mode**, and never let a client
  guess the mode of a DV-timings receiver from one. `32768x32768 @ 0/1` is the
  driver saying "ask me later", not a capability. Query the current signal
  (`sources::dv_timings`) or report NO modes; see "DV-TIMINGS RECEIVERS".
- **Never re-derive `gstlibuvch264src`'s quirk exclusion here.** It is tempting to
  copy the vid:pid pixel-rate cap into the caps projection — it is a dozen lines and
  removes a GStreamer dependency from enumeration. Do not: that puts device
  knowledge in two repos that will drift, and the drift IS the defect
  (`list-devices` offering `2160p50` on a camera the element always refused). Ask
  the element through `filter-deliverable-caps`; see "DELIVERABLE MODES".
- **An absent verdict must never subtract a mode.** `DeliverableModes::Unknown` —
  no plugin installed, an older plugin, a device with no USB ids — keeps the
  advertised ladder verbatim. Reporting fewer modes than a camera really has is a
  worse failure than reporting one too many: the first strands the operator with no
  usable option, the second fails one negotiation loudly.
- **A tier the engine cannot serve must be REFUSED IN WORDS, never by closing the
  socket.** A bare WebSocket close is indistinguishable from a dropped connection,
  so a client retries the same dead rung forever instead of descending its ladder.
  A build without the `webrtc` feature answers a `tier: webrtc` dial with
  `{"type":"webrtc-failed","reason":"unsupported"}` before closing — that frame is
  CeraUI's descent trigger. Any future "cannot serve this" path owes the same.
- **`SrtlaFeed` stays a named variant** (ADR-0001 Oracle caution — it is the
  in-process-bond swap point, never collapse it into `SrtDirect`-to-localhost).
- **`Rist` is feature-gated, NOT uninhabited-by-default.** RIST simple-profile egress
  (librist FFI) lives behind the non-default `rist` cargo feature, mirroring the
  `webrtc` feature: with the feature OFF (default dev/CI), `Rist` stays an uninhabited
  enum and `make_transport(Rist)` returns `NotImplemented` (the trybuild + seam guards
  still hold); with `--features rist` it is a real librist sender and the one
  `make_transport` arm flips to `Ok`. NEVER make librist a hard default dependency —
  the default gate must build with no librist installed.
- **No second preview encode for WebRTC** — the remote tier taps Task 27's shared
  H.264 access-unit stream (`appsrc → h264parse → rtph264pay → webrtcbin`); it must
  never add a second encoder. **Host-ICE-only — NO STUN, NO TURN** (ADR-0006 §5): the
  device and browser share a LAN, so `StunConfig::default()` / `PreviewConfig`'s
  `stun_server` default to `None` (no server-reflexive candidate, no public-IP leak);
  a TURN field is deliberately absent. An explicit STUN URI stays possible via config
  but is never a default and never shipped on. The `webrtcbin` media path is a runtime
  gst-plugins-bad + libnice dependency: the live path is behind the `webrtc` feature
  and skips when an element is absent (typed `webrtc-failed` → client ladder → MSE).
- **Never collapse the four preview-encode readings into one boolean.** Absent,
  `"software"`, `preview_hw_capability: false`, and a missing `preview_hw_capability`
  are four different facts (see "PREVIEW ENCODE"). Normalizing any pair either hides a
  working toggle or offers one the board cannot honour.
- **Never realize a platform-supplied element with `set_property_from_str`.** It PANICS
  on an unknown property and on an unparseable value. "This element takes this
  property" is a claim about the running image, not a compile-time fact — use the
  checked `graph/properties.rs` path so a mismatched plugin package degrades to a typed
  `property-failure` instead of killing the engine. This covers the CAPTURE paths too:
  `realize_capture_leg` and `probe_capture_leg_spec` are a parallel manual realizer and
  probe, and they each carried their own copy of the unchecked loop until F7.
- **Never default an absent `encoder_restarts`/`kernel_faults` to `0`, and never
  alert on their absolute value.** Absent means the engine was not able to ask —
  a passthrough session, a software encoder, a plugin predating the counter — so
  `?? 0` converts "unknown" into a positive claim of health, which is the exact
  failure the counters exist to remove. And the value starts at `0`, so an
  alert on "non-zero" is silent for the first restart and permanent afterwards:
  compare against the element's own previous sample. Equally: never read
  `kernel_faults: 0` as "the hardware is fine" — the plugin's fault bridge is
  opt-in and ships OFF, so it reads `0` on a normal image whether or not hardware
  faulted (see "THE ENCODER RESTART COUNTERS ARE READ NOW").
- **Never read an element property from a separately versioned plugin with a bare
  `property::<T>`.** It PANICS on a name the element does not carry AND on a type
  mismatch, so "this element exposes this property" is a claim about the installed
  `gstreamer1.0-rockchip-ceralive` package, not a compile-time fact. Check the
  `ParamSpec`'s name, type and READABLE flag first and degrade to "not watched" —
  the same rule the realizer already follows for property WRITES.
- **Never read `FrameLiveness` as "what the pipeline produced".** It advances only
  when the transport accepts media, even while the link is reported down.
  Acceptance alone cannot clear `down` or announce a resume while the peer
  is in doubt. Production is counted at the appsink-to-ring boundary.
  Conflating the two rolled back
  a good config for a link outage the gate explicitly waives (F1).
- **Never take a bitrate bound in isolation.** `reload-config` carries `min` and `max`
  independently, so validity is a property of the pair the session would END UP with.
  Resolve the complete pair before mutating anything, and publish it as ONE atomic —
  two atomics let the balancer read a floor and a ceiling nobody asked for together (F2).
- **Never drive the audio-meter handoff for a stream that opens no ALSA card.** The
  ADR-0007 §7 rows are different protocols: `none`/silence takes no lease at all. Ask
  `MeterMode` (derived from `resolve_audio_plan`, the same resolver the builder uses),
  never "is there a device string" — that question cannot tell embedded audio from
  silence, and answering it wrongly published a synthetic floor as a real level (F3).
- **Never await an engine method inside the IPC connection's inbound `select!` arm.**
  That is the whole connection's event stream, and `change-config` declares a 65 s
  worst case. Start the dispatch, poll it in its own arm, and keep the one-in-flight
  guard so replies stay in request order (F5).
- **Never hold the engine mutex across a bounded GStreamer probe.** The facade is built
  on short `inner` critical sections — `list-devices`, the watchdog read and every IPC
  control take the same lock. Snapshot under it, probe outside it, and commit only if
  the session generation still matches (F6).
- **Never open the stream graph before the idle preview's bounded NULL acknowledgement.**
  The idle path owns the RK3588 preview encoder; bypassing `enter_session` races two
  owners. A timeout is `preview-encoder-busy`, never permission to continue.
- **Don't hand-edit `tests/fixtures/pipelines/`.** Non-RK3588 files remain frozen
  ceracoder copies. The explicitly authorized P7-SHAPES refresh regenerates only
  changed RK3588 graphs and `fixtures.sha256`; its base-relative diff is reviewable.
- **Don't symlink fixtures** to `ceracoder/` — copies only (Rule D: the repo builds
  standalone in CI with no sibling checkout).
- **Don't link a sibling client or republish bindings.** CeraUI owns its client
  in `packages/cerastream` (ARCHITECTURE §7).
- **No path above the repo root** in any tracked file; the local orchestration
  scratch dir is gitignored and must appear in no other tracked file (Rule D).
- **Don't hand-bump per-crate versions** — they share the workspace CalVer version.
- **Don't add an internal dep to `cerastream-ipc`** — it is the standalone public-
  contract crate. The engine adapter (the `cerastream` **bin**) implements
  `cerastream-ipc::EngineControl`; the edge points bin → ipc. It lives in the bin, not
  `cerastream-core`, because the impl wires `cerastream-hal`/`cerastream-transport`,
  which depend on core — a core-side impl would be a dependency cycle (ADR-0002 sanctions
  a bin-side adapter). Adding `ipc → core` is still forbidden; keep business logic behind
  the trait, never in the IPC crate (dispatch only).
- **Never return early from a test because something is missing without
  `cerastream_testkit::skip!`.** A plain return counts as passed, also in CI. The only
  exceptions need real hardware, our own capture plugin or the opt-in PipeWire session,
  and are listed in [build.md](build.md) under "Missing test dependencies". A listed test
  prints what it left out.
- **Don't hand-edit `crates/cerastream-ipc/tests/fixtures/ipc/`** — they are generated by
  `crates/cerastream-ipc/tests/conformance.rs` (deterministic). Change a message
  shape in `messages.rs`/`events.rs` and `schema.md` together, then
  re-run `cargo test -p cerastream-ipc`. Update the CeraUI Zod mirror after merge.
- **Don't revert the aarch64 cross job to a bare `cargo check --target`** — the
  GStreamer/libsrt FFI means it now needs the `ci/cross/` arm64 sysroot (pkg-config
  cross + bindgen target). A plain `--target` build fails at pkg-config cross-probe.
- **Never dispatch a release from a feature branch, let a release action infer its tag
  target, or tolerate `+unknown` in a release binary.** `release-source` establishes one
  canonical SHA; every build checkout, `CERASTREAM_RELEASE_SHA`, binary-version check,
  atomic tag claim, and pre-/post-publication tag check must consume that exact output.
  Never replace `gh release create` with an action or upload path that reuses an existing
  release, and never add a bypass actor to `Immutable release tags`. See
  [`docs/notes/release-integrity.md`](../notes/release-integrity.md).
- **Never build the release `.deb` on the runner's own Ubuntu.** Its userland can
  differ from the declared device suite; a runner-linked engine can import symbols
  the board cannot resolve, and the failure lands on the operator as a service
  crash-loop, not a build error. Keep the `build` matrix in
  `debian:${TARGET_SUITE}-slim` (see "THE RELEASE `.deb` IS BUILT IN THE TARGET
  SUITE"). Equally: never swap the native runners for one QEMU cross-build — the
  container carries the userland, the runner still carries the architecture.
- **Never move the target suite into a workflow `env:` block or a same-job
  `$GITHUB_ENV` export.** GitHub resolves `container:` before the first step runs, so
  an export cannot reach it, and an `env:` block cannot read a file — it can only be a
  second spelling. It comes from the `resolve-suite` job's OUTPUTS.
- **Never spell the gst-plugins-rs pin a second time, and never bump it without the
  suite.** It is ABI-matched to the suite's GStreamer, so it lives in
  `ci/cross/target-suite.env` with `GST_RUNTIME_MINOR` and moves with it;
  `ci/check-gst-rev.sh` fails closed on either a minor mismatch or a literal
  re-spelling anywhere in `.github/workflows/` or `ci/`.
- **Never run the GLIBC floor gate on the engine binary alone.** The bundled
  `libgstfallbackswitch.so` is `dlopen`'d by the device's GStreamer, so an
  over-ceiling import there is invisible to apt and to `dpkg` — it surfaces as an
  element that will not load. Both ELFs, every time.
- **Don't pass QEMU off as hardware validation** — the emulated boot smoke proves
  the aarch64 ELF *starts*, nothing more. Hardware encoders (`nvv4l2*`/`mpp*`/`qsv*`)
  are validated ONLY on the real board (`tests/hw-smoke.sh`,
  `docs/notes/hardware-validation.md`); never promote a gated HAL claim to validated.
- **The encoder's runtime bitrate GObject property name and value unit are separate.**
  The first-party RK3588 `mpp*` encoders (`mpph264enc`/`mpph265enc`) expose
  `bitrate`/`bitrate-min`/`bitrate-max` in bits/second. Software and QSV encoders
  also expose `bitrate`, but in kilobits/second. The real property name lives in
  the HAL `BitrateProperty.gobject_property`, kept DISTINCT from the `element_name` instance handle
  (`venc_bps`/`venc_kbps`) the graph builder assigns and the 20 ms loop looks the
  encoder up by. `engine.rs::set_encoder_bitrate` resolves the property from the HAL
  (`encoder_bitrate_property`); `tests/hw-smoke.sh` Phase A mirrors it. Never
  re-hardcode a property name or scaling rule at a bitrate write site.

