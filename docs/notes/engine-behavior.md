# Engine behavior summaries

These summaries moved here from the former top-level README. Each one either
had no link of its own or linked only to a dated history note, which stays
unchanged. Summaries that link a living doc moved into that doc instead, under
its "Summary from the former README" section.

## Live camera examples

[EXISTS; host tests only]. These examples describe what reaches the program,
not proof that a remote player received a picture. See the [recovery policy](capture-leg-resilience.md#9-standby--the-last-camera-never-stops-the-picture)
and [layout transitions](capture-leg-resilience.md#composition-down-latch-then-suspend-then-resume).

### Start and change resolution

[Program picture confirmation](../agents/picture.md) [EXISTS; host tests only].
Start selects the requested camera before pictures can reach preview or
the stream. It waits for program video, not the [preview's first frame](../PREVIEW.md).
The first MPEG-TS program map lists video and the attached
audio tracks so players can discover both even when one starts late.
A capture Start needs a camera. Right after a replug, Start gives
[discovery](../agents/video-discovery.md) up to two seconds from the
request to list the cameras it names. You can still stop the attempt
or change the idle audio backend meanwhile. Another camera that takes
the same device number never stands in for the one you picked. An unused
camera that is swapped or unplugged while Start runs is left out
instead of stopping it. This does not cover a layout losing its second libuvc
camera at PAUSED: without a selector, that Start still fails.

If the selected USB H.264 or H.265 camera
fails negotiation, Start can check the same verified attachment once more
within the original two seconds. A slow close can use the remaining probe
time, but Start must confirm the close before opening the camera again.

If a USB camera sends no picture within two seconds of a live resolution or
frame rate change, the engine opens it once more, for up to two more seconds, before the
previous settings return. Stop, or unplugging the camera, ends that wait at once.

### Replace a camera or restore a layout

If you switch from picture-in-picture to side by side and the next settings
change fails, the engine restores side by side.
If only the second camera is unplugged when the engine restores a layout,
the main camera stays on air while the engine waits for the second one.

You can change the encoder while the inset camera is away. The engine
reports the missing inset and keeps the main picture. Selecting the
camera Auto already put on air still lets the inset return. If you
choose another available inset camera, it appears once the pair is stable.
Choosing a different main camera in settings also keeps the layout.
The new main stays on air and the selected inset returns when ready.
If the second camera disconnects as the layout returns, the main camera
continues alone. The engine still waits for the second camera.

When you switch the second camera in a live layout, the engine keeps the
old camera connected while it waits up to two seconds for a picture from
the replacement. You can still list devices or stop the stream during the wait.
If the engine is just reopening a lost second camera, your choice goes first: it
ends that attempt, which can take up to two more seconds.

If the main camera drops out of a picture-in-picture layout, the second
camera takes over. Changing the encoder or program output still lets
the layout return, even with automatic camera selection.
If you pick the second camera as main in settings while it covers, it
stays main. The original camera returns in the inset. With Auto on,
you can also choose the returning camera for the inset while the second
camera covers. The second camera stays main and Auto stays on.
Using Switch instead leaves the layout and keeps the camera you switched to.

If the backup on air cannot send the capture format you request,
the engine undoes the change. This also applies after you turn off
the layout or a camera drops during an earlier change.
If the backup disconnects during the
change, a working spare takes over. With no spare, the stream stays
on black until a camera returns.
If you move the inset or choose a different camera for it while you wait,
the layout returns with your latest choice.

Even if the main camera drops just after Start, a failed settings change
can restore the second camera alone or the layout once it returns.
If a third camera covers for both, the first layout camera ready for
its role takes over after three seconds. It stays on air until the
other camera is ready for three seconds too. If a settings change fails
in the meantime, the engine restores the camera that took over, not the spare.
If you stop before that camera proves its picture, the pending settings
change cannot use the spare's old picture to go ahead.

### Confirm or undo a live change

If you change settings just after Start, the engine checks the video on
air before replacing a camera, layout, test picture or network input.
Once the video passes that check, the engine can
restore the previous settings if the new connection fails.

Once live, losing the last camera
keeps the stream on black and the camera eligible to return. That includes
unplugging it in the middle of a settings change. When the engine rolls
back that change, it can keep streaming in silence if the microphone
disappears after its first check. The camera can return before the sound. This silence exception is only for
live rollback after preflight of a single unbound PipeWire microphone.
Confirm close and honor cancellation. It never applies to automatic transitions.

If a settings change cannot be confirmed while the stream continues, the engine reports
`rollback_failed`, `streaming`, and `picture_unconfirmed_live`. The trial
is not saved. The next edit uses the last accepted settings. A new camera
format applies to the chosen camera, even when it was the
backup. A change on an unused input does not shorten the chosen camera's
time to start. If the camera on air fails during Apply or rollback, the
stream can show black while an open backup warms up. The engine checks
the backup's video and the send result within the original time limit.

If the picked camera disconnects while the engine restores your settings,
the engine switches to a backup. If that camera also disconnects as it
opens, the next working camera takes over. With none left, the stream
stays on black standby until a camera returns.
If a backup covers for a passthrough camera, undoing a settings change
keeps the working picture. Once the original camera has been back for
three seconds, the engine tries passthrough again.

### USB presence and camera rates

A settings change that restarts the stream closes and reopens a USB H.264
or H.265 camera, and so does each attempt to bring a lost one back. Switching the
second camera of a live layout opens one and closes the other. The device list
keeps each camera meanwhile, unless it is unplugged or replaced by another.
A USB camera's microphone stays on the audio list. Changing resolution
does not report it as a lost camera.

The second camera uses a size and rate it offers. For example, a camera
limited to 20 fps can appear in a 30 fps stream. If you leave the size
unset, the engine uses the stream's default size to choose the second camera's mode.
For H.264 and H.265 cameras, the engine requests fractional rates such as
7.5, 23.976, 29.97, 59.94 and 119.88 fps in the form the camera plugin accepts.

On each [MJPEG camera open](../SOURCES.md#mjpeg-camera-open), the engine
skips incomplete or wrong-size opening pictures without extending the wait.
During [idle preview](../PREVIEW.md#camera-presence-during-open), a USB
H.264 or H.265 camera can lose its video node. The engine keeps it listed
while its verified USB attachment matches, not after unplug or replacement.

### Choose output shape and camera orientation

[Picture shape and output locks](../adr/schema.md#picture-shape) [EXISTS; host tests only].
When the running engine advertises `picture-shape`, choose widescreen, vertical
or `match-feed`. Match uses a picture from the selected input, including its
pixel aspect ratio. If there is no picture, send video or choose a fixed shape.
RTMP and SRT can send audio before the first picture. If a camera is still
closing after a failed read, the stream keeps running. Retry Apply once
the camera is free.
When the stream adapts to a backup, the backup uses its own capture format.
The picked camera keeps its format for when it returns.
If you switch back to it before the automatic return, changing another
setting keeps that camera on air.
On a locked stream, automatic backup adaptation can reduce the output size
but never enlarge it. Very wide or tall pictures can have black bars in the
[preview](../PREVIEW.md) without changing the stream size.
When a [backup camera](source-mode-ceiling.md) reports a range of
frame rates, the engine can use a rate inside it. If the camera lists rates
separately, the engine chooses from that list.
An MJPEG camera that lists 29.97 fps as `30000/1001` gets that exact
fraction during capture and when Match the feed measures the picture.
The stream rate stays the same.

[Camera orientation](../adr/schema.md#source-orientation) [EXISTS; host tests only].
With `source-orientation`, request landscape or portrait capture on a USB
camera at Start or when opening an idle preview. This does not rotate the
picture or change the output shape. A camera may open at a lower resolution
or frame rate. Only the chosen camera keeps the preference during recovery,
even if another camera takes its old device ID first. Apply checks the
selected camera's own modes before stopping the running stream, including
when the engine chooses the camera automatically.
After a manual switch, changing the output shape keeps the camera format,
size and frame rate already on air.

[Live program output](../agents/capability-contract.md#live-program-output) [PARTIAL].
When the running engine advertises `live-program-output`, Apply can change
the resolution, frame rate or both of a live camera transcode. A setting
you omit keeps its live value. Even after Switch, the camera on air stays
on air. For example, a camera that only offers 1080p30 can supply a
720p25 stream if the pipeline supports it. The engine scales and retimes
the picture. The camera still sends 1080p30.

An output edit keeps a working backup on air without forcing an early
return. An explicit camera pick takes precedence. A nonnative output
belongs to this stream only. Passthrough and a fresh Start still require
compatible camera settings.
Apply can open a newly listed camera. Clear the selection to let the engine
choose automatically. A quick switch requires an already open camera.
While camera loss leaves the program black, Apply asks you to try again and
keeps the stream waiting for a camera.

## Earlier behavior summaries

After a libuvc release, the barrier's identity-matched node is carried into the
actual rebuild. Runtime, known-good and explicit operator selections use its
discovery-derived ID before `applied` is emitted; an automatic operator selection
remains omitted. Pure executor tests cover renumbering, an unchanged node and
barrier failures without opening media or running native teardown.

Known-good proposals retain the selected camera's USB identity through
confirmation. A successful barrier relocates the confirmed rollback address only
when that identity matches; a camera that merely reused the old path is unchanged.
If the candidate fails, rollback restores the matching camera at its fresh node
and accepts the corresponding explicit selection before reporting `reverted`.

Apply Now keeps the stream's live bitrate bounds, failover policy and audio
adjustments. If Apply fails, rollback restores the proven capture configuration
with those live settings, and with the camera that was on air, even after a live
switch away from the camera that configuration was proven on. Source-fixed and refused bitrate requests do not
change what the next rebuild uses. If a live write succeeds during Apply, Apply
does not overwrite it, even when it repeats the previous value.
Camera recovery also keeps changes applied to the outgoing graph before it
retires. A reload waiting to save an audio backend cannot retune a new stream
that started while the reload was waiting.

**Losing a camera mid-stream no longer stops the stream (2026-09-23, host-verified).**
If every real camera drops out during a live session, the engine switches to a
black frame and keeps the SRT stream and any recording alive at a low bitrate
instead of raising an error or restarting into idle. It never substitutes a
test pattern. Status reports `capture.state = standby` and the moment any camera
comes back the picture returns. A camera that is slow to return is no longer
written off after five quick retries: the engine keeps probing on a slowing
schedule (2, 4, 8, 16, then every 30 seconds) for the whole session, and a real
replug restarts the quick retries. The camera you chose is put back on air only
after it has been stable for three seconds, so a flapping cable cannot make the
picture flicker between sources. Starting a stream with no working camera still
fails with a typed error; this changes what happens after the stream is up.

Returned capture chains start their consumers before their live source. Starting
the source first could pause it permanently on an inactive downstream pad while
status already reported recovery. A synthetic host regression forces that
scheduling order and requires a frame from the returned leg; see the
[live rebind startup contract](../agents/capture-leg-bus-errors-post-splice-degrade-2026-07-27.md#live-rebind-startup-order-2026-11-13-exists).

The sole streaming engine (Rust). It replaced the legacy C `ceracoder`, which was fully retired on 2026-06-11 (repo retained on GitHub for history). It captures video,
encodes it, and ships an MPEG-TS stream off the device over a bonded SRT path. It
runs as a long-lived `systemd` service (`cerastream.service`) and is driven by
CeraUI's backend over a structured JSON-RPC control plane.

ADR-0009 link-drill numbers are fixture-bound measurements, not universal
symmetric percentage targets. The [September Rock recovery analysis](transport-drill-20260919.md)
separates the clean packet-arrival floor, existing skip-to-live journal events,
and the watchdog's last-ping-relative deadline. It changes no runtime policy and
does not grant the convergence plan a timing PASS.

> **Historical status:** first boot (Task 29). All six engine crates are wired: the `cerastream` bin
> implements `cerastream-ipc::EngineControl` (`src/engine.rs`), composing the live
> program graph (`videotestsrc` legs → `fallbackswitch` → HAL encoder → `mpegtsmux` →
> `appsink` → `dyn Transport`/libsrt FFI) with the 20 ms bitrate loop and the JSON-RPC
> control plane. An end-to-end lifecycle test streams real SRT into `srt-live-transmit`
> for 60 s with a live bitrate change and an A→B input switch, exiting clean with an
> ffprobe-clean file. See `crates/cerastream/src/engine.rs` and `tests/e2e_stream.rs`.

Engine `2026.9.4` combines the canonical `gstreamer1.0-libuvcsrc` dependency
correction (#168) with honest forced-IDR event delivery and acceptance (#169).
Bindings `2026.9.7` corrected the `2026.9.6` validator that rejected
`applied:false`. Schema `0.18.0` was unchanged.
