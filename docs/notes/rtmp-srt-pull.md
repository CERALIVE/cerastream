# Note: possible future RTMP → SRT-pull ingest unification (follow-up)

**Status:** deferred / not implemented. Recorded as a follow-up when SRT ingest
became a loopback `srtsrc` caller pull (B2). No code change is proposed here.

## Context

As of B2, the two LAN ingest legs the engine re-ingests from the on-device MediaMTX
gateway are asymmetric:

- **RTMP** — `InputKind::RtmpLocalhost` stays on `rtmpsrc ! flvdemux`, dialing
  `rtmp://127.0.0.1/publish/live` (the MediaMTX RTMP publish path).
- **SRT** — `InputKind::SrtIngest` is now an `srtsrc` CALLER pulling the pinned URI
  `srt://127.0.0.1:4001?streamid=read:publish/live` (mode=caller) into `tsdemux` and one
  decoder per track, in one replaceable bin (`engine/network/srt_unit.rs`).
  MediaMTX refuses a reader at once while nobody publishes, and `srtsrc` redials with
  no wait of its own, so `crates/cerastream/src/engine/network/paced_reader.rs` holds
  it for one second between attempts (CERALIVE/CeraUI#812).

### When an SRT publisher leaves [EXISTS; host-verified, not yet run on a board]

`srtsrc` retries inside one read and reports nothing useful, so a live input is judged by
its decoded frames alone (`engine/network/standby.rs`, `network_ingest_tick`):

- **Lost** after 1.5 s without a decoded frame, even if frames are back before the engine
  looks, or at once after a reader or video decoder error, an end of stream, or a replaced
  video track. On air, the program goes to the black standby leg, the bitrate floor
  applies, and the embedded-audio switch falls back to silence. Off air, what the operator
  chose stays up.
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
  the input is not offered as a switch target. If the returning embedded sound is
  still queued, keep black until its first buffer leaves the audio switch. A bus
  message rechecks the same return conditions without waiting another supervision
  tick. Silence cannot release the picture. A missing track needs no wait, and
  a stalled track cannot hold video beyond one input latency window from the
  first decoded picture.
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
`true` here, `false` for RTMP, whose ended ingest stays ended until the next Start.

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
  `rtmpsrc`/`flvdemux` element dependency in the engine.
- **Cost / risk:** the engine would no longer touch RTMP directly, so it loses any
  RTMP/enhanced-RTMP-specific handling. FLV/enhanced-RTMP codec coverage (e.g. HEVC
  or AV1 over enhanced-RTMP) would then be bounded by what MediaMTX can remux into
  MPEG-TS, not by `flvdemux`. Whether that is a real limitation depends on the
  publisher codecs we choose to support.

## Why it is deferred

B2's scope is SRT-only (`InputKind::SrtIngest` → `srtsrc` caller). Changing RTMP
ingest is explicitly out of scope: `InputKind::RtmpLocalhost` stays on `rtmpsrc`.
This note exists only so a future maintainer weighing "why are there two ingest
legs?" finds the unification idea, its trade-off, and the deliberate decision to
keep RTMP on `rtmpsrc` for now.
