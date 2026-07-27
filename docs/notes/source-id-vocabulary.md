# Note: the VideoSource-id vocabulary, and why the engine rejected its own

Status: **[EXISTS]** — fixed 2026-07-27.
Code: `crates/cerastream/src/engine/hardware.rs` (`HAL_SOURCE_ID_ALIASES`),
`crates/cerastream/src/engine/tests/general.rs`
(`every_advertised_source_id_is_accepted_by_start`).

## Context

A `pipeline` id makes a full round trip across three repos before it reaches a
GStreamer element:

```
cerastream-hal *_SOURCE_KINDS          (VideoSourceDescriptor::id)
   -> Engine::capabilities_impl        (engine/devices.rs — copies `d.id` verbatim)
   -> get-capabilities sources[].id    (wire; `z.string()`, no enum)
   -> CeraUI offered-pipeline registry (built from `cap.id` verbatim, no renaming)
   -> operator picks a source; persisted to config.json as `pipeline`
   -> streaming.start { pipeline }     (wire, verbatim again)
   -> source_kind_from_pipeline()      (engine/hardware.rs)  <-- validated HERE
   -> capture_intent_from_pipeline()   -> CaptureIntent::Explicit(SourceKind)
   -> explicit_input_kind()            -> InputKind
   -> SourceSpec::build()              -> real GStreamer elements
```

The id is never renamed anywhere on that path. **The HAL spelling is therefore the
wire contract**, all the way from the descriptor table to the validator.

`source_kind_from_pipeline` did not know that. It matched only
`SourceKind::as_str()` (`cerastream-core/src/graph/spec.rs`) plus a
`TEST_PATTERN_ALIASES` carve-out — a *different* vocabulary that nothing on the
wire ever used. The two tables were free to drift and had:

| HAL id (advertised) | `SourceKind::as_str` (accepted) | Matched? |
|---------------------|----------------------------------|----------|
| `camlink`           | `camlink`                        | yes |
| `hdmi`              | `hdmi`                           | yes |
| `usb_mjpeg`         | `usb_mjpeg`                      | yes |
| `v4l_mjpeg`         | `v4l_mjpeg`                      | yes |
| `libuvch264`        | `libuvc_h264`                    | **NO** |
| `rtmp`              | `rtmp_localhost`                 | **NO** |
| `srt`               | `srt_port_4000`                  | **NO** |
| `test`              | `test_pattern`                   | yes, via `TEST_PATTERN_ALIASES` |

So the engine answered `get-capabilities` with ids it would then reject on
`streaming.start`:

```json
{"success": false, "error": "start_invalid",
 "failure": {"phase": "start-rpc", "code": -32602,
             "message": "invalid params: unknown pipeline id 'libuvch264'",
             "retriable": false}}
```

The reject happens in parameter validation — before any device is opened, any
graph is built, or GStreamer/libuvc is touched at all. Reproduced live on an
RK3588 (Radxa ROCK 5B+) with a DJI Osmo Pocket 3 on `/dev/video3`, a genuine
UVC 1.5 camera advertising `MJPG` + `H264` via `VIDIOC_ENUM_FMT`. Neither preview
nor streaming worked for that device, and this was the entire reason.

Blast radius, from the guard test's own output — 8 board/id pairs:

- `rk3588`: `libuvch264`, `rtmp`, `srt`
- `jetson`: `libuvch264`, `rtmp`, `srt`
- `n100`: `libuvch264`, `rtmp`
- `generic`: none (it offers only `camlink`, `v4l_mjpeg`, `test`)

i.e. **every UVC-H.264/H.265 camera and both network ingests were unstartable on
every hardware board.** Only the test pattern and the direct-`v4l2src` families
ever worked.

## Decision

Accept the advertised spellings engine-side; do **not** rename the HAL ids.

`HAL_SOURCE_ID_ALIASES` sits beside `TEST_PATTERN_ALIASES` in `engine/hardware.rs`
and is consulted in `source_kind_from_pipeline` after the test-pattern carve-out
and before the `as_str` scan. Three rows, one per drifted id. The change is purely
additive: every canonical spelling still resolves, which
`canonical_source_kind_spellings_still_resolve` pins.

**Why not rename the HAL ids to match `as_str`** — that is the tidier-looking fix
and it is a breaking wire change:

- `libuvch264` is already persisted as `pipeline` in the `config.json` of real
  devices in the field (confirmed on the test board).
- The ids are published in `@ceraui/rpc`'s `DEVICE_KIND_TO_PIPELINE_ID`, which
  CeraUI consumes as a **version-pinned npm dependency** — engine and UI update
  independently, so a rename desynchronizes them for the whole gap.
- CeraUI validates the operator's pick against the offered set, so a renamed id
  strands every already-configured device on a `pipeline` the new engine no longer
  offers.

The alias direction costs three table rows and breaks nothing.

## Consequence

Drift is now a build failure. `every_advertised_source_id_is_accepted_by_start`
walks all four HAL boards through the *production* entry points and reports every
mismatch in one message rather than dying on the first. Three companion tests fence
the table in from the other sides: no stale expectation rows, no redundant alias
rows, and canonical spellings still resolving.

### Points of truth, reconciled

Four id tables exist. They are now consistent for everything reachable from the
wire:

1. `cerastream-hal` `*_SOURCE_KINDS` — **the wire contract.** Advertised, echoed
   back, validated.
2. `SourceKind::as_str` — the engine's canonical internal spelling. Still matched,
   now no longer the *only* thing matched.
3. `cerastream-hal::id_to_input_kind` — accepts the HAL spellings *correctly*
   (`libuvch264`, `rtmp`, `srt`) and always did. It has **no production call
   sites**: it is a CeraUI-parity table exercised only by its own unit tests. The
   live path goes `source_kind_from_pipeline -> explicit_input_kind` instead. A
   correct table sitting next to the broken one is precisely why this bug survived
   review — `every_offered_source_is_buildable` proved every HAL id maps to an
   `InputKind`, which looked like the invariant was covered, but that test drives
   the table nothing calls.
4. `dump_pipeline.rs::parse_source` — a developer diagnostic CLI, deliberately
   canonical-only (it exists for byte-stable pipeline comparison in
   `adding-a-platform.md`). Not on the wire; intentionally left alone.

### Not changed (needs a coordinated CeraUI PR if ever wanted)

CeraUI maps device kinds `uvc_h264` **and** `uvc_h265` to the same pipeline id
`libuvch264` (`packages/rpc/src/capabilities/intersect-caps.ts`). There is no
`libuvch265` wire id, and none is needed: the engine resolves
`SourceKind::LibuvcH264` through `libuvc_matched_kind`, which already prefers the
capture codec matching the requested output when the camera advertises both. A
dual-codec UVC camera therefore gets an H.265 capture leg from the `libuvch264`
id. `SourceKind::UvcH265` / `libuvc_h265` stays reachable through the canonical
spelling only.
