<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## PREVIEW LATE JOINERS + THE IDLE PREVIEW'S OWN DEVICE (2026-07-27) [EXISTS]

Two independent defects, both surfacing as "the local preview is broken", both
found by driving the real preview WebSocket on a Rock 5B+.

### A consumer that joins a WARM leg must still be sent the decoder init

`PreviewServer` fans events out over a `tokio::broadcast`, which never replays to
a receiver that subscribed late — and a leg publishes its `Config` exactly ONCE,
when it starts. Two consequences, and the tiers do NOT behave the same:

- **WebCodecs self-heals.** `render_au` rebuilds a config from the next keyframe
  (`CodecConfig::webcodecs_from_keyframe`), so a late joiner recovers within one
  GOP.
- **MSE cannot.** Its `sent_config` is settable ONLY by an explicit `Config`
  event, so a late joiner drops EVERY fMP4 segment, forever, and the viewer hangs
  on "Connecting…" with no error frame to descend on.

That is the whole "preview fails unless you wait 5-10 s before retrying" report.
The re-dial an operator performs on stop→start lands INSIDE
`IDLE_TEARDOWN_DEBOUNCE` (2 s), which deliberately keeps the leg warm and skips
`activate` — the exact path that publishes no new config. Worse, it is
self-sustaining: the hung client retries, each retry cancels the pending teardown,
so the pipeline is never rebuilt. The operator has to stop clicking long enough
for the debounce to actually fire.

Measured on the board, MSE, same binary, same source, only the gap changing:

| stop→start gap | pre-fix warm re-dial | post-fix |
|---|---|---|
| 200 ms | **0 frames, 0 bytes** | 36 frames |
| 1000 ms | **0 frames, 0 bytes** | 36 frames |

Two changes, both in `preview/server.rs`:

- **`ConfigCache`** records the latest `Config` per tier and replays it to a
  consumer that did NOT activate the leg. It is cleared when the leg is
  (re)activated and when the debounced teardown fires, so a cached config can
  never describe a pipeline that no longer exists.
- **`tx.subscribe()` moved BEFORE `activate()`.** A leg publishes its config as
  soon as it starts producing; subscribing afterwards raced that very config,
  which is why a COLD start also failed intermittently. This ordering is
  load-bearing — do not move the subscription back below activation.

### …and the ACTIVE-SESSION publisher needs MORE than that cache (2026-07-31)

`ConfigCache` fixed the WARM rejoin. It could not fix the mid-stream case, and the
difference is worth understanding before touching either.

A live stream's preview comes from the program tap plus a sidecar `IdleMseMuxer`.
It was historically stood up when the session leg was installed; it is now deferred
until the first actual MSE consumer, so WebCodecs-only and unattended sessions create
no `mp4mux`. Once created, `mp4mux` emits `ftyp`+`moov` exactly once per pipeline run,
and `PreviewLeg::deactivate` closes a **valve** — it does not tear the muxer down. So
the session publisher outlives the cache clear and has already spent its only init.
Result, measured on a Rock 5B+ against one live
stream (reproduced identically through the `/preview` proxy AND directly against
`127.0.0.1:9997`, which is what proved it engine-side rather than proxy-side):

| dial | tier | before | after |
|---|---|---|---|
| 1st of the session | `mse` | init +307 ms, 39 frags | init +280 ms, 39 frags |
| re-dial +5 s | `mse` | **0 frames, 0 control, no error, 8 s** | init **+4 ms**, 40 frags |
| re-dial +4 s | `webcodecs` | 199 AUs | 200 AUs |
| re-dial +4 s | `mse` | **0 frames, 0 control, no error, 8 s** | init **+3 ms**, 40 frags |

So it was **every MSE dial after the first one of a stream session** — not merely
every re-dial, and not specifically a second concurrent subscriber: two concurrent
subscribers both got zero when neither was the session's first dial.

**Do NOT "fix" this by keeping the cache across the clear.** The cache can outlive
its producer across a session boundary: an idle preview caches init `I1`, teardown
fires, a stream starts and installs a leg whose muxer has not emitted yet, and a dial
arrives. Replaying `I1` would set `sent_config` and then DROP the session's real
`I2`, leaving MSE appending one muxer's fragments against another muxer's `moov` —
worse than the hang. The clear semantics are correct; the cache is simply the wrong
carrier.

The init instead rides the activation, whose lifetime is provably the publisher's:
`PreviewActivation::Resumed(Option<CodecConfig>)` means "the publisher was already
running and will never republish; here is what it already sent" (`None` ⇒ a fresh
init is already in flight). `SharedPreviewLeg` keeps `session_mse_init` behind its
OWN lock — never `state`'s, same self-deadlock reason as `geometry`, and the writer
is the gst streaming thread — and resets it in `install()` and `leave_session()`,
i.e. wherever the leg it belongs to is replaced or dropped. A cached init therefore
**cannot** describe a dead muxer. The IDLE path passes `None` and is unchanged: it
is rebuilt every activation, so it always republishes.

### A tier that cannot be initialised must SAY SO (2026-07-31)

The same drill found a second, independent defect: a consumer whose init never
arrived was left on an open, completely silent socket — no media, no control frame,
no error, indefinitely. That is the one preview outcome this file forbids (see
"typed preview failures"): the client has no event to descend the tier ladder on.

`PreviewTimings::init_deadline` (5 s; measured init arrival is ~300 ms, so ~16×
headroom) now emits the typed `preview-error` frame. It reuses the existing
`pipeline-failed` reason — **no new wire vocabulary, so CeraUI needed no new case**.
It is suppressed once a config has been sent and once any `preview-error` has already
gone out, so it can never double-report over a typed activation failure. Negative
control from the same board run: all 8 post-fix probes ran 8 s (past the deadline)
and each reported exactly ONE control frame — it does not false-fire on a healthy
dial.

Coverage: `preview_ws.rs` `a_dial_into_an_active_session_is_replayed_the_init_its_publisher_already_sent`
and `a_tier_whose_init_never_arrives_is_told_so_instead_of_being_left_silent`. The
fixture `SessionPublisherLeg` models what `ProduceOnceConfigLeg` structurally cannot
— a producer started once, INDEPENDENTLY of activation. In the older fixture the
producer is *restarted by* the activation, so every activation republishes an init,
which is exactly why this defect survived the warm-rejoin review.

### The IDLE preview holds a device too

`held_devices` (see below) taught `list-devices` not to read a STREAMING leg's
libuvc open as an unplug. The idle preview opens a capture device the same way
and detaches `uvcvideo` identically, but it is not a `Session` leg, so
`Session::held_devices` could not see it. Measured: with an idle preview on the
DJI, the camera was absent from `list-devices` for a 12 s window — and CeraUI
asks the engine first, so the operator's source row disappeared while its own
preview was on screen. Any hotplug of an UNRELATED device forced the rescan that
made it visible, which is why it read as "touching one camera makes the other
one vanish".

`SharedPreviewLeg` now records the device its idle pipeline holds
(`IdleBuildOutcome::Built(pipeline, held)`), and `list_devices_result` unions it
alongside the session set. Same three scoping properties as the streaming half:
keyed on the resolved `InputKind` (never a model), bound to the pipeline
(`SharedPreviewLegState::take_idle` drops the record with it — never call
`idle.take()` directly), and empty while no preview runs. Recorded only once the
pipeline reaches PLAYING.

Post-fix on the board: `/dev/video1` retained in `list-devices` for a whole 20 s
preview (pre-fix: dropped for 12 s). A ~0.8 s transient remains at teardown,
between the held record being dropped and the registry debounce committing the
returning node — bounded and self-correcting, deliberately not papered over.

