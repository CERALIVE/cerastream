# Secondary source-mode ceiling [PARTIAL — host-tested]

`engine/capture/source_mode.rs` classifies a discovered device's **selected media
type** against a session's resolution and frame rate. It chooses the largest
advertised resolution no wider or taller than the session and then the highest
supported frame rate no faster than the session. The verdict distinguishes Native,
Retimed, Rescaled, RetimedRescaled, and Unusable. Unusable retains both session
values rather than concealing a source-negotiation refusal.

Rate selection first reads entries at the selected resolution. Backup and
secondary rates use the same preset tolerance as the configuration (less than
0.01 fps), so rounded fractions match 29.97 or 59.94 without admitting 30 or
60 above those ceilings. If no scalar
entry spells it, it judges the selected media type's whole rate ladder, as the
existing BRIO composition rate ceiling did. The device advertises a width list
`{4096,3840}` at height 2160; discovery stores that structure with `width=None`,
`height=2160`, and the rate list intact. At a 3840×2160 session ceiling the
unknown scalar width is **not** evidence that only 1080p is possible: keep the
session resolution at the matching known height and select 30 fps from the
device-wide ladder. A camera with only exact 1920×1080 entries instead resolves
to 1920×1080 when the session asks for 3840×2160. Media types never mix, so a
dual-format camera's H.264 rates cannot select an MJPEG source mode.

In composition, only the **secondary** applies both selected axes to its source
`Overrides`. The primary and `composition_caps` output retain the session's
exact resolution and rate. The result is calculated without GStreamer or I/O;
actual source readiness still belongs to the capture probe. Host tests include
all 30 resolution/rate request pairs across three ladders, exact and unusable
controls, and a strict-inequality mutation. No additional board qualification
is claimed by this change.

## Switching backups [EXISTS, host tests only]

At Start and rejoin, always probe the normal request first. If it fails,
an unbound H.264, H.265 or MJPEG spare with an `Unusable` verdict and both
settings present can use one scheduled retry on that node. Try the largest
listed preset size that fits, otherwise the smallest above. At that size use
the highest listed preset rate at or below the request, otherwise the lowest
above. Require the exact emitted fraction at that size in that format.
Ranges, partial lists, missing dimensions or rates, and lack of a matching
preset leave the original probe unchanged. The selected camera keeps its request.

After a failed substitute, the next probe uses the normal request. The
substitute never becomes the route's settings, even after a node change.

This lets a 1080p-only primary rejoin on its original node before Restore
when the stream adapted to 720p. Restore still looks up the old node ID;
this retry does not address Restore after the primary changes nodes.
The scaler and `videorate` still target the running output. `Retimed` and
`Rescaled` describe shortfalls only; `Above` is non-native with no shortfall.
Capture can cost more USB bandwidth and decoding work. A listed mode is not
proof of readiness: the normal probe, live open and retry policy still apply.
