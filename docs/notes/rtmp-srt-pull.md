# Note: possible future RTMP → SRT-pull ingest unification (follow-up)

**Status:** deferred / not implemented. Recorded as a follow-up when SRT ingest
became a loopback `srtsrc` caller pull (B2). No code change is proposed here.

## Context

As of B2, the two LAN ingest legs the engine re-ingests from the on-device MediaMTX
gateway are asymmetric:

- **RTMP** — `InputKind::RtmpLocalhost` stays on `rtmpsrc ! flvdemux`, dialing
  `rtmp://127.0.0.1/publish/live` (the MediaMTX RTMP publish path).
- **SRT** — `InputKind::SrtIngest` is now an `srtsrc` CALLER pulling the pinned URI
  `srt://127.0.0.1:4001?streamid=read:publish/live` (mode=caller), feeding the same
  `decodebin` demux path. See `crates/cerastream-core/src/sources/spec.rs`.
  MediaMTX refuses a reader at once while nobody publishes, and `srtsrc` redials with
  no wait of its own, so `crates/cerastream/src/engine/network/paced_reader.rs` holds
  it for one second between attempts (CERALIVE/CeraUI#812).

MediaMTX already terminates an RTMP publish and can re-serve that same program over
SRT (it remuxes RTMP/FLV → MPEG-TS internally). That opens a possible future
simplification.

## The possible follow-up (NOT decided, NOT implemented)

Unify both ingest legs onto a single `srtsrc` CALLER pull path: let a phone/OBS
publish to MediaMTX over RTMP (or SRT) as today, but have the ENGINE always pull the
program back over SRT (`srtsrc ! decodebin`) regardless of the publish protocol.
MediaMTX does the RTMP→TS remux; the engine keeps exactly one ingest code path.

### What it would trade

- **Gain:** one ingest leg instead of two — a single `srtsrc ! decodebin` chain, one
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
