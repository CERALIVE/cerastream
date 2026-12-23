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

## Automatic backups [EXISTS, host-tested]

On Start and rejoin, a switching session checks each spare against the current
capture ceilings before opening it. Within a format, a smaller preset can fit
when the largest size offers only faster rates. If a complete ladder rules out
the preferred codec, Auto checks the other supported families before opening
anything. This is not a retry in another format after a failed open.

If no supported family fits, the spare stays degraded and off the switch list.
The next rejoin check reads the current inventory without charging a probe
failure. Missing dimensions or rates, ranges, and incomplete lists still get
the normal probe. A list or array that loses a range when converted to scalar
rates is incomplete. A renumbered spare keeps the original request for later
returns, not the smaller size or slower rate chosen for one open.

The selected camera, bound presets and the primary awaiting Restore are not
unused spares. After adaptation, match the primary by stable identity across
node changes. The backup's lower ceiling cannot disqualify it. A reused node
number alone cannot transfer the preset or prove that the primary returned.
Only the current open counts toward the three-second Restore dwell.
Idle preview treats saved sizes as hints, not these ceilings.

## Composition

Only the composition **secondary** applies both selected axes to its source
`Overrides`. The primary and `composition_caps` output retain the session's
exact resolution and rate. The result is calculated without GStreamer or I/O;
actual source readiness still belongs to the capture probe. Host tests include
all 30 resolution/rate request pairs across three ladders, exact and unusable
controls, and a strict-inequality mutation. No additional board qualification
is claimed by this change.
