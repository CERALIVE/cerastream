# Note: possible future RTMP → SRT-pull ingest unification (follow-up)

**Status:** deferred / not implemented. Recorded as a follow-up when SRT ingest
became a loopback `srtsrc` caller pull (B2). No code change is proposed here.

## Context

As of B2, the two LAN ingest legs the engine re-ingests from the on-device MediaMTX
gateway are asymmetric:

- **RTMP** — `InputKind::RtmpLocalhost` reads with `rtmp2src ! flvdemux`, dialing
  `rtmp://127.0.0.1/publish/live` (the MediaMTX RTMP publish path). H.265 published over
  RTMP is [read over SRT](#h265-published-over-rtmp-exists-host-verified-not-yet-run-on-a-board).
- **SRT** — `InputKind::SrtIngest` is now an `srtsrc` CALLER pulling the pinned URI
  `srt://127.0.0.1:4001?streamid=read:publish/live` (mode=caller) into `tsdemux` and one
  decoder per track, in one replaceable bin (`engine/network/srt_unit.rs`).
  MediaMTX refuses a reader at once while nobody publishes, and `srtsrc` redials with
  no wait of its own, so `crates/cerastream/src/engine/network/paced_reader.rs` holds
  it for one second between attempts (CERALIVE/CeraUI#812).

### How the RTMP reader keeps up [EXISTS; host-verified, not yet run on a board]

- The source is `rtmp2src`, never `rtmpsrc`. To end a read, `rtmpsrc` closes its librtmp
  session on the thread that asks, without a lock, while its own thread still uses it. If
  the gateway closes the connection at that moment too, both threads free the same tables
  and the engine crashes with SIGSEGV. If the gateway sends nothing, the read does not
  end: Stop then failed after 1.5 s while a publisher was connected but frozen. Every Stop,
  failed Start and change away from RTMP ends the read this way. GStreamer 1.26.2 to
  1.28.10 all do this, and 1.28 marks `rtmpsrc` as deprecated. `rtmp2src` ends a read under
  a lock and does not touch the connection for it.
- `rtmp2src` loses a connection that is stopped before the gateway has answered `connect`,
  `createStream` and `play`: the socket and the source stay behind until the engine ends.
  `gst_rtmp_connection_set_cancellable` cancels the wrong object, in GStreamer 1.26.2 to
  1.28.10 and on its main branch. Once the source has stopped, nothing outside can free
  them, so the reader hangs up just before (`engine/network/rtmp_line.rs`). The source
  then sees a closed connection and frees everything itself.
- To find that socket, each reader connects to a name of its own, `rtmp-<n>.localhost`, and
  GLib reports the connection made for it. GLib takes such a name for this machine without
  a lookup, and tries `::1` before `127.0.0.1`. The gateway listens on both.
- `rtmp2src` hands over each picture as soon as it has arrived. (`rtmpsrc` waited until a
  read was full, which made still pictures too late for the switch.)
- `rtmp2src` counts in bytes by default. The reader sets it to time, so `flvdemux` keeps the
  publisher's timestamps instead of starting its own clock at the first one.
- MediaMTX closes a reader that comes before a publisher's first pictures, and `rtmp2src`
  then ends its stream. `engine/network/rtmp_reader.rs` keeps that from the program and
  starts the source again every 250 ms until the first media. The 5 s limit of Start
  ends the attempts. A Start or change that is given up calls off the next dial before
  its graph is taken down, and closing the reader does too, so nothing dials while it
  closes. A connection that is refused is still reported at once, and a publisher that
  leaves later still ends its input.
- A reader gets its first picture from the next keyframe, within the same 5 s. A
  publisher that sends one every 2 s is always in time.

### H.265 published over RTMP [EXISTS; host-verified, not yet run on a board]

MediaMTX sends H.265 over RTMP only to a reader that lists `hvc1` in the `fourCcList` of its
`connect` (Enhanced RTMP). Otherwise it leaves the video out and logs `skipping track 1
(H265)`. GStreamer cannot read it that way (CERALIVE/CeraUI#810):

- `rtmp2src` never sends the list, in GStreamer 1.26.2 to 1.28.10 and on its main branch.
  `extra-connect-args` adds arguments after the `connect` object, where MediaMTX does not
  look, and refuses objects.
- `flvdemux` reads H.265 from 1.28 on. The one of 1.26.2, which the device has, says
  `unsupported video codec tag 0`.

Over SRT the gateway serves the same program whole. So before a graph for `rtmp` is built, and
before its picture is measured, `engine/network/gateway.rs` asks the gateway:

1. **Over RTMP.** `onMetaData` comes first and has `videocodecid` 0 if there is no video for
   this reader. H.265 without sound leaves nothing to send, so the reader is closed at once.
   The same happens while nobody publishes. Any other answer, a refused connection, and no
   answer within 1 s all keep the RTMP reader.
2. **Over SRT, only then.** The program has to list H.265 within 3 s. Without sound it starts
   with the next keyframe.

If both hold, the leg is the SRT one described below, under the id `rtmp_localhost` and the
pipeline `rtmp`. H.264 costs one more short connection to the gateway, 15 to 100 ms on a
workstation, and is then read exactly as before.

**A publisher that comes while Start waits.** Nobody publishes yet, so the graph gets the RTMP
reader, which dials every 250 ms. H.264 is served there as soon as it comes. H.265 is not: the
reader takes a program without video as a refusal and dials again. After every refusal
`engine/network/late_h265.rs` asks the gateway over SRT, beside the reader. Once it lists
H.265, the SRT leg takes the place of the RTMP reader in the same graph. Nothing had come from
that reader, so microphones and the connection to the relay stay as they are. The first
picture then has 3 s more, but Start always answers within 9 s, because CeraUI waits 10 s. The
short read for Match feed does the same within its own 4.85 s.

Outside that wait nothing asks. A publisher that comes after Start has failed needs a new Start,
with H.264 as with H.265.

### When an SRT publisher leaves [EXISTS; host-verified, not yet run on a board]

`srtsrc` retries inside one read and reports nothing useful, so a live input is judged by
its decoded frames alone (`engine/network/standby.rs`, `network_ingest_tick`):

- **Lost** after 1.5 s without a decoded frame, even if frames are back before the engine
  looks, or at once after a reader or video decoder error, an end of stream, or a replaced
  video track. On air, the program goes to the black standby leg, the bitrate floor
  applies, and the embedded-audio switch falls back to silence. Off air, what the operator
  chose stays up.
- The first black frame keeps the last on-air SRT picture's exact color labels
  when the formats are compatible and the picture has limited or unspecified
  range. This also applies to black frames already queued.
  If one format says `mono` and the other omits the view mode, they can still
  match. Both must describe a single view, with multiview flags absent or zero
  on both sides. The pixel layout and memory type must still match.
  For full-range video, an incompatible format or a picture from an earlier
  stream, black keeps its limited-range BT.709 format. The returning publisher
  supplies its own color labels.
- **Rebuilt** once per loss and at most once a second. The old unit must confirm its close
  before the next one is built, and nothing it still sends can reach the program. A
  publisher that comes back and leaves again is a new loss: an RK3588 decoder kept across
  a gap may stamp frames as if the gap never happened.
- Before linking a replacement reader, the engine takes that input's `videorate`
  to READY and restores its parent state. This clears the previous picture and
  its color labels. Otherwise the first HD frame after an SD publisher can reach
  the encoder labeled BT.601 instead of BT.709. If either step fails, the reader
  stays disconnected and the engine retries the rebuild.
- **Back** after 500 ms of unbroken video, if the program is still on standby. Until then
  the input is not offered as a switch target. The embedded switch keeps producing
  samples, but the program sends silence while waiting for video. A missing track
  needs no wait. A stalled track gets one input latency window from the first
  decoded picture. Only fresh PCM accumulating behind the selector's clock wait
  can use a second window. The first publisher buffer at the audio output wakes
  the same return check immediately; selecting a pad alone proves nothing.
- **One presentation cut** (`engine/network/standby/cut.rs`). Both raw switches
  convert PTS through their own time segments. At rejoin, use the first publisher
  picture on the output cadence at or after the silence already sent. Discard
  earlier pictures and zero the PCM prefix before that same running time, including
  a partial audio buffer. Leave subsequent timestamps and configured audio delay
  alone. Another loss closes the cut again. A switch by hand leaves this automatic
  return path. Startup does not pass through a return cut.
- `tests/srt_return_output.rs` in the engine tests audio-first, video-first and
  ordinary rejoins in one received MPEG-TS. It decodes with original timestamps
  and compares tone onset to the first white frame, not callback wall time or
  the timestamp of the last black frame.
- Sound that cannot be decoded is drained and logged. It never takes the video down. A
  replaced sound track hands over to the next one inside the same unit: some publishers
  repeat an outdated track list to every new reader, so reconnecting would never end.
- Start needs a decoded video frame within its existing limit: black and silence flow
  without a publisher and prove nothing. An RTMP or SRT input that cannot be built fails
  the Start, so no test pattern goes on air in its place.
- A `change-config` is refused with `srt-input-unavailable` while the input has no video,
  also one to another source: if that source failed, the engine would have to come back to
  a publisher that is not there, and the stream would end.
- Both switches are told the input's latency up front (`min-upstream-latency`) so the
  first pictures have the same pacing as later ones. On SRT Start, pattern and black
  buffers enter the switch from the first publisher picture's running time onward.
  Earlier buffers can start a timeout that discards the first pictures even in manual
  mode. Waiting until that picture leaves the switch instead would leave no black
  frame ready for an immediate reader error. The temporary probes pass caps and
  other events throughout. The automatic embedded audio switch can
  use silence once video is decoded or one input latency window has elapsed,
  whichever comes first. This keeps silence flowing even without a reader.
  Neither startup guard is reinstalled on a rebuild.

`status.active_encode.capture.network_auto_resume` tells CeraUI which advice is right:
`true` here, also for an `rtmp` stream that is read over SRT, and `false` for RTMP, whose
ended ingest stays ended until the next Start. An RTMP
input that only froze is `true` as well while
[black covers it](synthetic-fallback-timing.md#on-demand-test-pictures-exists-host-tests-only):
it returns once it plays again. If its publisher leaves meanwhile, the answer is `false`
from then on.

MediaMTX already terminates an RTMP publish and can re-serve that same program over
SRT (it remuxes RTMP/FLV → MPEG-TS internally). That opens a possible future
simplification.

## The possible follow-up (NOT decided, NOT implemented)

Unify both ingest legs onto a single `srtsrc` CALLER pull path: let a phone/OBS
publish to MediaMTX over RTMP (or SRT) as today, but have the ENGINE always pull the
program back over SRT (the same unit) regardless of the publish protocol.
MediaMTX does the RTMP→TS remux; the engine keeps exactly one ingest code path.

### What it would trade

- **Gain:** one ingest leg instead of two — a single SRT unit, one
  reconnect story (see `engine/network/paced_reader.rs`), one demux path, and no
  `rtmp2src`/`flvdemux` element dependency in the engine.
- **Cost / risk:** the engine would no longer touch RTMP directly, so it loses any
  RTMP/enhanced-RTMP-specific handling. FLV/enhanced-RTMP codec coverage (e.g. HEVC
  or AV1 over enhanced-RTMP) would then be bounded by what MediaMTX can remux into
  MPEG-TS, not by `flvdemux`. Whether that is a real limitation depends on the
  publisher codecs we choose to support.

## Why it is deferred

B2's scope is SRT-only (`InputKind::SrtIngest` → `srtsrc` caller). Changing RTMP
ingest is explicitly out of scope: `InputKind::RtmpLocalhost` keeps its own reader.
This note exists only so a future maintainer weighing "why are there two ingest
legs?" finds the unification idea, its trade-off, and the deliberate decision to
keep the RTMP reader for now.
