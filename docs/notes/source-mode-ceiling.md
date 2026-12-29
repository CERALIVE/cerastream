# Secondary source-mode ceiling [PARTIAL — host-tested]

`engine/capture/source_mode.rs` classifies a discovered device's **selected media
type** against a session's resolution and frame rate. It chooses the largest
advertised resolution no wider or taller than the session and then the highest
supported frame rate no faster than the session. The verdict distinguishes Native,
Retimed, Rescaled, RetimedRescaled, and Unusable. Unusable means no preset
fits. A camera can still use an exact mode it offers.

**Fresh Start versus live output.** A fresh Start keeps the selected
camera's native checks. The size and rate ceilings apply to backups
and the inset. With [live-program-output](../agents/capability-contract.md#live-program-output)
on this connection, a live transcode can also use the serving camera's
own size and rate, including for the main camera in a layout. Resolve
both from the same capture family. Scale or retime to the valid program
output without changing the camera's advertised modes.

Switch selects an open camera. A later output edit keeps that camera
unless the operator picks another one. An omitted axis keeps its live
value. Rejoin uses the returning camera's offers against the same
stream's accepted output. A nonnative output is not an idle preset,
a fresh Start mode or a passthrough option. See [camera recovery](capture-leg-resilience.md#live-program-output-and-camera-choice-partial).

For a backup or inset camera, both the initial choice and the fallback check use the
presets inside each reported range. If no preset fits, the camera can open
at an exact endpoint. In a 720p30 stream, a 720p camera offering 5 to 20 fps
opens at 20 fps. A camera offering only 852x480 at 5 to 60 fps opens at
852x480 at 30 fps. A list of 5 and 60 fps does not include 30 fps.

The inset route keeps the resolved stream settings, including the default
size when none was saved. The compositor output stays fixed at the
resolved program size and rate regardless of either input's capture mode.
Start, a live swap and a rejoin
choose from the current camera's modes, not the previous camera's choice.
If every mode is larger or faster, the nearest one can take more capture
bandwidth. No listed mode means the probe still decides readiness.

`capture_leg_spec` converts an exact H.264 or H.265 mode only when building
the camera request. It recovers the nearest interval in 100 ns ticks from
the V4L2 fraction. The plugin accepts whole rates and `24000/1001`,
`30000/1001`, `60000/1001` or `120000/1001` within one tick. Other rates
need the interval itself: `15/2` becomes `10000000/1333333`. A shortened
fraction cannot distinguish intervals that round to the same value.
Ranking, saved modes and MJPEG fractions stay unchanged.

Rate selection first reads entries at the selected resolution. Listed
rates use the same preset tolerance as the configuration (less than
0.01 fps), so rounded fractions match 29.97 or 59.94 without admitting 30 or
60 above those ceilings. The BRIO advertises widths `{4096,3840}` at height
2160. When discovery retains the list, each width gets that entry's rates.
If only the height remains, the resolver keeps the session width at that
height and uses the selected media type's rates. Either way, the BRIO can
open at 3840×2160 at 30 fps. A camera with only exact 1920×1080 entries instead resolves
to 1920×1080 when the session asks for 3840×2160. Media types never mix, so a
dual-format camera's H.264 rates cannot select an MJPEG source mode.

The tolerance is for choosing a preset, not for asking a camera to open.
For MJPEG capture and Match the feed measurement, `listed_mode` uses the
matching fraction at that size if the preset fraction is absent. A camera
can require `2997/100` or `30000/1001` even though the program uses `7013/234`.
H.264 and H.265 keep the plugin's preset fractions, not V4L2's shortened ones.
An explicit MJPEG orientation or fallback already carries its own rate.

A selected camera with none of the preset sizes is
[opened at its own](../adr/schema.md#camera-own-size). The result is calculated without GStreamer or I/O;
actual source readiness still belongs to the capture probe.

**Historical host results.** In the original composition checks, only the
secondary applied both axes to its source `Overrides`. The primary and
`composition_caps` output kept the session's exact size and rate. Tests covered
all 30 resolution/rate request pairs across three ladders, exact and unusable
controls, and a strict-inequality mutation. Those results do not qualify
live output changes or establish additional board support.
