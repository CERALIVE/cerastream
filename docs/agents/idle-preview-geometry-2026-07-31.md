<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## IDLE PREVIEW GEOMETRY (2026-07-31) [EXISTS]

An operator who configured `720p` watched the camera stay at `3840x2160`. The
stream leg was never at fault — it passes real overrides and constrains correctly.
The idle preview built its source leg from `Overrides::default()`, and an empty
override set produces NO capsfilter at all:

```
caps of peer:      video/x-h264, width=(int)[1,32767], height=(int)[1,32767], …
Negotiated caps:   video/x-h264, width=(int)3840, height=(int)2160, framerate=30/1
```

With an open range `libuvch264src` picks the camera's maximum mode: the
highest-bandwidth USB alt-setting, a needless MPP decode, and a preview that does
not represent what the stream would send.

### Where the geometry comes from

`ResolvedEncode.requested` holds the configured capture hint. `overrides`
adds source defaults, and `output` carries program pixels and cadence for
normalization, standby, composition and status. Neither defaults nor program
pixels are saved as a camera preference.

The idle encoder uses a separate in-memory copy of the program dimensions.
Apply and discard update or restore it together with the capture hint.
Only the camera hint survives a process restart. A 1280x720 camera used for
a 720x1280 program still receives a 1280x720 request after Stop, while the
preview encoder produces 360x640.

Idle preview checks the hint against the chosen capture format's deliverable
modes. Width lists keep the rates of their own entry. A continuous rate range
admits supported rates between its endpoints, unlike a list of two rates.
The capture plugin's exclusions apply before the check. If the hint does not
fit, the backup camera resolver supplies a candidate. One filtered entry
must offer both requested axes. Unconfigured axes stay open. If no preset
fits, the device negotiates instead. Without per-mode data, the configured
hint still applies.

`engine/preview_leg/capture_geometry.rs` holds the last capture geometry the engine RESOLVED.
It is recorded inside `build_session`, immediately after `resolve_session_encode`
validates the wire params — not after a successful start. Three consequences, all
deliberate:

- **`start` and `change-config` both feed it** with no extra call site, because
  both build their session through `build_session`.
- **A stream that never connects still teaches it.** An operator whose SRT relay
  is down still gets an idle preview at their configured geometry, and the fix is
  provable on a board with no reachable ingest.
- **There is no second fallible resolve to swallow.** An earlier attempt re-ran
  `resolve_overrides` at the commit site behind `if let Ok(overrides) = …`, a
  silent-failure path. Recording the ALREADY-resolved value removes the error
  rather than logging it.

It is persisted to the unit's `StateDirectory` (`/var/lib/cerastream`), so a
freshly booted device previews at the configured geometry instead of relearning it
from the first stream. This is the opposite call from `change_policy::KnownGood`,
and the difference is intentional: a rollback target must have proven itself on
THIS boot, a preview hint need not. A missing or unwritable state directory is
never fatal — it degrades to in-memory and says so on stderr.

### The gap this does NOT close

The engine only learns geometry from `start`/`change-config`, and `change-config`
requires `Streaming`. An operator who changes resolution while IDLE and never
streams leaves the engine on the previous value (stale, but still far closer to
intent than camera-maximum). Closing it needs `resolution`/`framerate` on a wire
message the engine accepts while idle — `reload-config` is the natural home — plus
the matching CeraUI emit. Additive on both sides; not done here.

### Proving it

Assert the CAPSFILTER, never just the resolved `InputKind`. `plan_idle_preview`
exists as a pure seam for exactly this: it returns the `GraphSpec` the pipeline is
realized from, so `idle_preview_constrains_capture_to_the_configured_geometry` can
read the caps string on the element directly downstream of `libuvch264src`. A
prior fix attempt shipped a green test that asserted only the `InputKind` — which
was already correct — while the board still negotiated 4K.

