# Pipeline shapes

Generated from the real `graph::build` GraphSpec, not hand-maintained launch recipes.
Regenerate with `REGENERATE=1 cargo test -p cerastream-core --test pipelines_doc`.
Default test mode requires byte-identical output. Each one-liner is followed by
the lossless production `render_launch_string` dump (roles, properties and links).

All examples request 1920×1080 at 60 fps, AAC output, and overlay enabled.
RK3588 capture examples supply explicit representative devices; omitted devices
must resolve through a probe or fail typed. Legacy profiles retain their defaults.
These are single-source builder shapes, not a dump of an active switching or
composition session. Runtime adds its switch, preview and transport boundaries.
The historical SRT builder endpoint is UDP loopback; the live engine pulls
MediaMTX through srtsrc. Ingest audio is AAC; output Opus is separately selectable.
HDMI current-format negotiation can bypass conversion for exact-target NV12;
see [HDMI negotiation](notes/hdmirx-negotiation.md).

PipeWire capture streams join `node.group=(string)pipewire.dummy` through the shared
source constructor, including program inputs and the idle meter. Program streams also set
`node.dont-fallback` and `node.dont-move`: a missing microphone ends the stream.
The runtime capture bridge is `pipewiresrc -> normalize -> appsink` feeding a stable
live, time-format `appsrc` in the program graph. Both pipelines share the system
monotonic clock and base time. The bridge corrects impossibly new PipeWire PTS
and reports capture latency. The 100 ms queue drops audio more than 20 ms late
relative to that latency.
The isolated host harness requires sample age <=100 ms after a five-second delayed
start and <=50 ms throughout sixty seconds of steady delivery. Physical-device
drift qualification remains separate. Signed pad-offset delay stays unchanged.

The runtime ALSA program leg disables source clock provision and native skew slaving.
It normalizes to F32LE/48 kHz/stereo, relabels the input rate in integer Hz through
capssetter, then resamples back to the fixed format in the in-process element
cerastreamdriftresample, before the device/silence switch.
The program keeps its system clock. The adapter removes driver PTS and DTS before
normalization. Output time follows delivered PCM frames. See [ALSA clock notes](notes/alsa-drift.md)
for the controller, measured limits and separate hardware qualification.

## Runtime hooks

| BELABOX hook | Builder element name | Typed role |
| --- | --- | --- |
| venc_bps | venc_bps (MPP/Jetson), venc_kbps (QSV/software) | Encoder |
| overlay | overlay | Overlay |
| v_delay | v_delay | VideoDelay |
| a_delay | a_delay | AudioDelay |

Hooks are absent when a shape does not carry the corresponding role. MPP's
`venc_bps` is an instance name; its runtime property is `bitrate` in bits/second.

## rk3588

### hdmi / H264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src device=/dev/video7 io-mode=dmabuf ! identity name=ptsfixup signal-handoffs=TRUE ! identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE ! identity name=v_delay signal-handoffs=TRUE ! videorate ! video/x-raw,framerate=60/1 ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph264enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 width=1920 height=1080 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source device=/dev/video7 io-mode=dmabuf
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 videorate
#7 capsfilter caps=video/x-raw,framerate=60/1
#8 rgaconvert
#9 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 mpph264enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 width=1920 height=1080
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:CARD=capture
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### hdmi / H265

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src device=/dev/video7 io-mode=dmabuf ! identity name=ptsfixup signal-handoffs=TRUE ! identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE ! identity name=v_delay signal-handoffs=TRUE ! videorate ! video/x-raw,framerate=60/1 ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph265enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 width=1920 height=1080 ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source device=/dev/video7 io-mode=dmabuf
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 videorate
#7 capsfilter caps=video/x-raw,framerate=60/1
#8 rgaconvert
#9 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 mpph265enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 width=1920 height=1080
#13 h265parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:CARD=capture
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### usb_mjpeg / H264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src device=/dev/video7 io-mode=dmabuf ! image/jpeg,width=1920,height=1080,framerate=60/1 ! identity name=v_delay signal-handoffs=TRUE ! mppjpegdec ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph264enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source device=/dev/video7 io-mode=dmabuf
#3 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 mppjpegdec
#6 rgaconvert
#7 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#8 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#9 queue
#10 mpph264enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#11 h264parse config-interval=-1
#12 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#13 alsasrc role=audio_source device=hw:CARD=capture
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 0
13 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### usb_mjpeg / H265

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src device=/dev/video7 io-mode=dmabuf ! image/jpeg,width=1920,height=1080,framerate=60/1 ! identity name=v_delay signal-handoffs=TRUE ! mppjpegdec ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph265enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source device=/dev/video7 io-mode=dmabuf
#3 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 mppjpegdec
#6 rgaconvert
#7 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#8 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#9 queue
#10 mpph265enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#11 h265parse config-interval=-1
#12 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#13 alsasrc role=audio_source device=hw:CARD=capture
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 0
13 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### libuvc_h264 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src index=0 ! video/x-h264,width=1920,height=1080,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h264parse ! mppvideodec ! identity name=v_delay signal-handoffs=TRUE ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph264enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source index=0
#3 capsfilter caps=video/x-h264,width=1920,height=1080,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 h264parse
#6 mppvideodec
#7 identity name=v_delay role=v_delay signal-handoffs=TRUE
#8 rgaconvert
#9 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 mpph264enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:CARD=capture
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### libuvc_h264 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src index=0 ! video/x-h264,width=1920,height=1080,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h264parse ! mppvideodec ! identity name=v_delay signal-handoffs=TRUE ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph265enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source index=0
#3 capsfilter caps=video/x-h264,width=1920,height=1080,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 h264parse
#6 mppvideodec
#7 identity name=v_delay role=v_delay signal-handoffs=TRUE
#8 rgaconvert
#9 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 mpph265enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#13 h265parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:CARD=capture
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### libuvc_h265 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src index=0 ! video/x-h265,width=1920,height=1080,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! mppvideodec ! identity name=v_delay signal-handoffs=TRUE ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph264enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source index=0
#3 capsfilter caps=video/x-h265,width=1920,height=1080,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 h265parse
#6 mppvideodec
#7 identity name=v_delay role=v_delay signal-handoffs=TRUE
#8 rgaconvert
#9 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 mpph264enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:CARD=capture
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### libuvc_h265 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src index=0 ! video/x-h265,width=1920,height=1080,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! mppvideodec ! identity name=v_delay signal-handoffs=TRUE ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph265enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:CARD=capture ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source index=0
#3 capsfilter caps=video/x-h265,width=1920,height=1080,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 h265parse
#6 mppvideodec
#7 identity name=v_delay role=v_delay signal-handoffs=TRUE
#8 rgaconvert
#9 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 mpph265enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#13 h265parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:CARD=capture
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### rtmp_localhost / H264

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! identity name=v_delay signal-handoffs=TRUE ! h264parse ! mppvideodec ! videorate ! video/x-raw,framerate=60/1,format=NV12 ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph264enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h264parse config-interval=-1 ! mux.  demux.audio ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 h264parse
#7 mppvideodec
#8 videorate
#9 capsfilter caps=video/x-raw,framerate=60/1,format=NV12
#10 rgaconvert
#11 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#12 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#13 queue
#14 mpph264enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#15 h264parse config-interval=-1
#16 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#17 aacparse
#18 avdec_aac
#19 identity name=a_delay role=a_delay signal-handoffs=TRUE
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
3:audio -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### rtmp_localhost / H265

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! identity name=v_delay signal-handoffs=TRUE ! h264parse ! mppvideodec ! videorate ! video/x-raw,framerate=60/1,format=NV12 ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph265enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h265parse config-interval=-1 ! mux.  demux.audio ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 h264parse
#7 mppvideodec
#8 videorate
#9 capsfilter caps=video/x-raw,framerate=60/1,format=NV12
#10 rgaconvert
#11 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#12 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#13 queue
#14 mpph265enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#15 h265parse config-interval=-1
#16 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#17 aacparse
#18 avdec_aac
#19 identity name=a_delay role=a_delay signal-handoffs=TRUE
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
3:audio -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### srt_port_4000 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  udpsrc uri=udp://127.0.0.1:4001 buffer-size=8388608 ! tsdemux name=demux  demux. ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! identity name=v_delay signal-handoffs=TRUE ! mppvideodec ! videorate ! video/x-raw,framerate=60/1,format=NV12 ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph264enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h264parse config-interval=-1 ! mux.  demux. ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 udpsrc role=video_source uri=udp://127.0.0.1:4001 buffer-size=8388608
#3 tsdemux name=demux role=demux
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 mppvideodec
#7 videorate
#8 capsfilter caps=video/x-raw,framerate=60/1,format=NV12
#9 rgaconvert
#10 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 mpph264enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 aacparse
#17 avdec_aac
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
3 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### srt_port_4000 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  udpsrc uri=udp://127.0.0.1:4001 buffer-size=8388608 ! tsdemux name=demux  demux. ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! identity name=v_delay signal-handoffs=TRUE ! mppvideodec ! videorate ! video/x-raw,framerate=60/1,format=NV12 ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph265enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h265parse config-interval=-1 ! mux.  demux. ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 udpsrc role=video_source uri=udp://127.0.0.1:4001 buffer-size=8388608
#3 tsdemux name=demux role=demux
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 mppvideodec
#7 videorate
#8 capsfilter caps=video/x-raw,framerate=60/1,format=NV12
#9 rgaconvert
#10 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 mpph265enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#14 h265parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 aacparse
#17 avdec_aac
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
3 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### test_pattern / H264

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12 ! queue ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph264enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12
#4 queue
#5 rgaconvert
#6 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#7 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#8 queue
#9 mpph264enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#10 h264parse config-interval=-1
#11 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#12 audiotestsrc role=audio_source
#13 capsfilter caps=audio/x-raw,channels=2,rate=48000
#14 voaacenc role=audio_encoder bitrate=128000
#15 aacparse
#16 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 0
12 -> 13
13 -> 14
14 -> 15
15 -> 16
16 -> 0
```

</details>

### test_pattern / H265

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12 ! queue ! rgaconvert ! video/x-raw(memory:DMABuf),format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! mpph265enc name=venc_bps zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120 ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12
#4 queue
#5 rgaconvert
#6 capsfilter caps=video/x-raw(memory:DMABuf),format=NV12
#7 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#8 queue
#9 mpph265enc name=venc_bps role=encoder zero-copy-pkt=0 rc-mode=cbr header-mode=each-idr qp-max=51 gop=120
#10 h265parse config-interval=-1
#11 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#12 audiotestsrc role=audio_source
#13 capsfilter caps=audio/x-raw,channels=2,rate=48000
#14 voaacenc role=audio_encoder bitrate=128000
#15 aacparse
#16 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 0
12 -> 13
13 -> 14
14 -> 15
15 -> 16
16 -> 0
```

</details>

### audio_only / X264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

### audio_only / H264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

### audio_only / H265

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

## generic

### camlink / X264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! videoconvert ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! avenc_aac bitrate=131072 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=v_delay role=v_delay signal-handoffs=TRUE
#4 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#5 queue
#6 videoconvert
#7 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#8 h264parse config-interval=-1
#9 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#10 alsasrc role=audio_source device=hw:2
#11 identity name=a_delay role=a_delay signal-handoffs=TRUE
#12 volume volume=1.0
#13 audioconvert
#14 avenc_aac role=audio_encoder bitrate=131072
#15 aacparse
#16 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 0
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 16
16 -> 0
```

</details>

### camlink / H264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! videoconvert ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! avenc_aac bitrate=131072 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=v_delay role=v_delay signal-handoffs=TRUE
#4 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#5 queue
#6 videoconvert
#7 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#8 h264parse config-interval=-1
#9 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#10 alsasrc role=audio_source device=hw:2
#11 identity name=a_delay role=a_delay signal-handoffs=TRUE
#12 volume volume=1.0
#13 audioconvert
#14 avenc_aac role=audio_encoder bitrate=131072
#15 aacparse
#16 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 0
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 16
16 -> 0
```

</details>

### v4l_mjpeg / X264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=v_delay signal-handoffs=TRUE ! image/jpeg,width=1920,height=1080,framerate=60/1 ! jpegparse ! jpegdec ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! videoconvert ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! avenc_aac bitrate=131072 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=v_delay role=v_delay signal-handoffs=TRUE
#4 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#5 jpegparse
#6 jpegdec
#7 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#8 queue
#9 videoconvert
#10 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#11 h264parse config-interval=-1
#12 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#13 alsasrc role=audio_source device=hw:2
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 avenc_aac role=audio_encoder bitrate=131072
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 0
13 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### v4l_mjpeg / H264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=v_delay signal-handoffs=TRUE ! image/jpeg,width=1920,height=1080,framerate=60/1 ! jpegparse ! jpegdec ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! videoconvert ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! avenc_aac bitrate=131072 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=v_delay role=v_delay signal-handoffs=TRUE
#4 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#5 jpegparse
#6 jpegdec
#7 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#8 queue
#9 videoconvert
#10 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#11 h264parse config-interval=-1
#12 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#13 alsasrc role=audio_source device=hw:2
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 avenc_aac role=audio_encoder bitrate=131072
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 0
13 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### test_pattern / X264

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! videoconvert ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 videoconvert
#8 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#9 h264parse config-interval=-1
#10 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#11 audiotestsrc role=audio_source
#12 capsfilter caps=audio/x-raw,channels=2,rate=48000
#13 voaacenc role=audio_encoder bitrate=128000
#14 aacparse
#15 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 0
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
```

</details>

### test_pattern / H264

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! videoconvert ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 videoconvert
#8 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#9 h264parse config-interval=-1
#10 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#11 audiotestsrc role=audio_source
#12 capsfilter caps=audio/x-raw,channels=2,rate=48000
#13 voaacenc role=audio_encoder bitrate=128000
#14 aacparse
#15 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 0
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
```

</details>

### audio_only / X264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

### audio_only / H264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

## n100

### v4l_mjpeg / X264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=ptsfixup signal-handoffs=TRUE ! identity name=v_delay signal-handoffs=TRUE ! image/jpeg,width=1920,height=1080,framerate=60/1 ! vajpegdec ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#6 vajpegdec
#7 capsfilter caps=video/x-raw,format=NV12
#8 videoconvert
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#12 h264parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 alsasrc role=audio_source device=hw:1
#15 capsfilter caps=audio/x-raw,rate=48000,channels=2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### v4l_mjpeg / H264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=ptsfixup signal-handoffs=TRUE ! identity name=v_delay signal-handoffs=TRUE ! image/jpeg,width=1920,height=1080,framerate=60/1 ! vajpegdec ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh264enc name=venc_kbps rate-control=1 target-usage=7 low-latency=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#6 vajpegdec
#7 capsfilter caps=video/x-raw,format=NV12
#8 videoconvert
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 qsvh264enc name=venc_kbps role=encoder rate-control=1 target-usage=7 low-latency=true
#12 h264parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 alsasrc role=audio_source device=hw:1
#15 capsfilter caps=audio/x-raw,rate=48000,channels=2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### v4l_mjpeg / H265

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=ptsfixup signal-handoffs=TRUE ! identity name=v_delay signal-handoffs=TRUE ! image/jpeg,width=1920,height=1080,framerate=60/1 ! vajpegdec ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh265enc name=venc_kbps gop-size=120 rate-control=1 target-usage=7 low-latency=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#6 vajpegdec
#7 capsfilter caps=video/x-raw,format=NV12
#8 videoconvert
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 qsvh265enc name=venc_kbps role=encoder gop-size=120 rate-control=1 target-usage=7 low-latency=true
#12 h265parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 alsasrc role=audio_source device=hw:1
#15 capsfilter caps=audio/x-raw,rate=48000,channels=2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### libuvc_h264 / X264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h264,width=1920,height=1080,framerate=60/1,profile=high ! identity name=ptsfixup signal-handoffs=TRUE ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h264parse ! qsvh264dec ! identity name=v_delay signal-handoffs=TRUE ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h264,width=1920,height=1080,framerate=60/1,profile=high
#4 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#5 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#6 h264parse
#7 qsvh264dec
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 capsfilter caps=video/x-raw,format=NV12
#10 videoconvert
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:1
#17 capsfilter caps=audio/x-raw,rate=48000,channels=2
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### libuvc_h264 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h264,width=1920,height=1080,framerate=60/1,profile=high ! identity name=ptsfixup signal-handoffs=TRUE ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h264parse ! qsvh264dec ! identity name=v_delay signal-handoffs=TRUE ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh264enc name=venc_kbps rate-control=1 target-usage=7 low-latency=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h264,width=1920,height=1080,framerate=60/1,profile=high
#4 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#5 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#6 h264parse
#7 qsvh264dec
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 capsfilter caps=video/x-raw,format=NV12
#10 videoconvert
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 qsvh264enc name=venc_kbps role=encoder rate-control=1 target-usage=7 low-latency=true
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:1
#17 capsfilter caps=audio/x-raw,rate=48000,channels=2
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### libuvc_h264 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h264,width=1920,height=1080,framerate=60/1,profile=high ! identity name=ptsfixup signal-handoffs=TRUE ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h264parse ! qsvh264dec ! identity name=v_delay signal-handoffs=TRUE ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh265enc name=venc_kbps gop-size=120 rate-control=1 target-usage=7 low-latency=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h264,width=1920,height=1080,framerate=60/1,profile=high
#4 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#5 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#6 h264parse
#7 qsvh264dec
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 capsfilter caps=video/x-raw,format=NV12
#10 videoconvert
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 qsvh265enc name=venc_kbps role=encoder gop-size=120 rate-control=1 target-usage=7 low-latency=true
#14 h265parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:1
#17 capsfilter caps=audio/x-raw,rate=48000,channels=2
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### libuvc_h265 / X264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h265,width=1920,height=1080,framerate=60/1 ! identity name=ptsfixup signal-handoffs=TRUE ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! qsvh265dec ! identity name=v_delay signal-handoffs=TRUE ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h265,width=1920,height=1080,framerate=60/1
#4 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#5 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#6 h265parse
#7 qsvh265dec
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 capsfilter caps=video/x-raw,format=NV12
#10 videoconvert
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:1
#17 capsfilter caps=audio/x-raw,rate=48000,channels=2
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### libuvc_h265 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h265,width=1920,height=1080,framerate=60/1 ! identity name=ptsfixup signal-handoffs=TRUE ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! qsvh265dec ! identity name=v_delay signal-handoffs=TRUE ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh264enc name=venc_kbps rate-control=1 target-usage=7 low-latency=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h265,width=1920,height=1080,framerate=60/1
#4 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#5 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#6 h265parse
#7 qsvh265dec
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 capsfilter caps=video/x-raw,format=NV12
#10 videoconvert
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 qsvh264enc name=venc_kbps role=encoder rate-control=1 target-usage=7 low-latency=true
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:1
#17 capsfilter caps=audio/x-raw,rate=48000,channels=2
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### libuvc_h265 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h265,width=1920,height=1080,framerate=60/1 ! identity name=ptsfixup signal-handoffs=TRUE ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! qsvh265dec ! identity name=v_delay signal-handoffs=TRUE ! video/x-raw,format=NV12 ! videoconvert ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh265enc name=venc_kbps gop-size=120 rate-control=1 target-usage=7 low-latency=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h265,width=1920,height=1080,framerate=60/1
#4 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#5 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#6 h265parse
#7 qsvh265dec
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 capsfilter caps=video/x-raw,format=NV12
#10 videoconvert
#11 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#12 queue
#13 qsvh265enc name=venc_kbps role=encoder gop-size=120 rate-control=1 target-usage=7 low-latency=true
#14 h265parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:1
#17 capsfilter caps=audio/x-raw,rate=48000,channels=2
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### rtmp_localhost / X264

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! identity name=v_delay signal-handoffs=TRUE ! h264parse ! qsvh264dec ! videorate ! video/x-raw,framerate=60/1,format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  demux.audio ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 h264parse
#6 qsvh264dec
#7 videorate
#8 capsfilter caps=video/x-raw,framerate=60/1,format=NV12
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#12 h264parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 aacparse
#15 avdec_aac
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 audioconvert
#18 voaacenc role=audio_encoder bitrate=128000
#19 aacparse
#20 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
3:audio -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 0
```

</details>

### rtmp_localhost / H264

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! identity name=v_delay signal-handoffs=TRUE ! h264parse ! qsvh264dec ! videorate ! video/x-raw,framerate=60/1,format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh264enc name=venc_kbps rate-control=1 target-usage=7 low-latency=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  demux.audio ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 h264parse
#6 qsvh264dec
#7 videorate
#8 capsfilter caps=video/x-raw,framerate=60/1,format=NV12
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 qsvh264enc name=venc_kbps role=encoder rate-control=1 target-usage=7 low-latency=true
#12 h264parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 aacparse
#15 avdec_aac
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 audioconvert
#18 voaacenc role=audio_encoder bitrate=128000
#19 aacparse
#20 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
3:audio -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 0
```

</details>

### rtmp_localhost / H265

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! identity name=v_delay signal-handoffs=TRUE ! h264parse ! qsvh264dec ! videorate ! video/x-raw,framerate=60/1,format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh265enc name=venc_kbps gop-size=120 rate-control=1 target-usage=7 low-latency=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  demux.audio ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 h264parse
#6 qsvh264dec
#7 videorate
#8 capsfilter caps=video/x-raw,framerate=60/1,format=NV12
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 qsvh265enc name=venc_kbps role=encoder gop-size=120 rate-control=1 target-usage=7 low-latency=true
#12 h265parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 aacparse
#15 avdec_aac
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 audioconvert
#18 voaacenc role=audio_encoder bitrate=128000
#19 aacparse
#20 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
3:audio -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 0
```

</details>

### test_pattern / X264

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#8 h264parse config-interval=-1
#9 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#10 audiotestsrc role=audio_source
#11 capsfilter caps=audio/x-raw,channels=2,rate=48000
#12 voaacenc role=audio_encoder bitrate=128000
#13 aacparse
#14 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 0
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
```

</details>

### test_pattern / H264

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh264enc name=venc_kbps rate-control=1 target-usage=7 low-latency=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 qsvh264enc name=venc_kbps role=encoder rate-control=1 target-usage=7 low-latency=true
#8 h264parse config-interval=-1
#9 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#10 audiotestsrc role=audio_source
#11 capsfilter caps=audio/x-raw,channels=2,rate=48000
#12 voaacenc role=audio_encoder bitrate=128000
#13 aacparse
#14 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 0
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
```

</details>

### test_pattern / H265

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh265enc name=venc_kbps gop-size=120 rate-control=1 target-usage=7 low-latency=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1,format=NV12
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 qsvh265enc name=venc_kbps role=encoder gop-size=120 rate-control=1 target-usage=7 low-latency=true
#8 h265parse config-interval=-1
#9 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#10 audiotestsrc role=audio_source
#11 capsfilter caps=audio/x-raw,channels=2,rate=48000
#12 voaacenc role=audio_encoder bitrate=128000
#13 aacparse
#14 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 0
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
```

</details>

### decklink / X264

```text
mpegtsmux name=mux ! appsink name=appsink  decklinkvideosrc device-number=0 connection=sdi mode=14 video-format=8bit-yuv ! identity name=ptsfixup signal-handoffs=TRUE ! identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE ! identity name=v_delay signal-handoffs=TRUE ! videoconvert ! video/x-raw,format=I420 ! vapostproc ! video/x-raw,format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 decklinkvideosrc role=video_source device-number=0 connection=sdi mode=14 video-format=8bit-yuv
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 videoconvert
#7 capsfilter caps=video/x-raw,format=I420
#8 vapostproc
#9 capsfilter caps=video/x-raw,format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:1
#16 capsfilter caps=audio/x-raw,rate=48000,channels=2
#17 identity name=a_delay role=a_delay signal-handoffs=TRUE
#18 volume volume=1.0
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
#22 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### decklink / H264

```text
mpegtsmux name=mux ! appsink name=appsink  decklinkvideosrc device-number=0 connection=sdi mode=14 video-format=8bit-yuv ! identity name=ptsfixup signal-handoffs=TRUE ! identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE ! identity name=v_delay signal-handoffs=TRUE ! videoconvert ! video/x-raw,format=I420 ! vapostproc ! video/x-raw,format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh264enc name=venc_kbps rate-control=1 target-usage=7 low-latency=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 decklinkvideosrc role=video_source device-number=0 connection=sdi mode=14 video-format=8bit-yuv
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 videoconvert
#7 capsfilter caps=video/x-raw,format=I420
#8 vapostproc
#9 capsfilter caps=video/x-raw,format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 qsvh264enc name=venc_kbps role=encoder rate-control=1 target-usage=7 low-latency=true
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:1
#16 capsfilter caps=audio/x-raw,rate=48000,channels=2
#17 identity name=a_delay role=a_delay signal-handoffs=TRUE
#18 volume volume=1.0
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
#22 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### decklink / H265

```text
mpegtsmux name=mux ! appsink name=appsink  decklinkvideosrc device-number=0 connection=sdi mode=14 video-format=8bit-yuv ! identity name=ptsfixup signal-handoffs=TRUE ! identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE ! identity name=v_delay signal-handoffs=TRUE ! videoconvert ! video/x-raw,format=I420 ! vapostproc ! video/x-raw,format=NV12 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! qsvh265enc name=venc_kbps gop-size=120 rate-control=1 target-usage=7 low-latency=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:1 ! audio/x-raw,rate=48000,channels=2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 decklinkvideosrc role=video_source device-number=0 connection=sdi mode=14 video-format=8bit-yuv
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 videoconvert
#7 capsfilter caps=video/x-raw,format=I420
#8 vapostproc
#9 capsfilter caps=video/x-raw,format=NV12
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 qsvh265enc name=venc_kbps role=encoder gop-size=120 rate-control=1 target-usage=7 low-latency=true
#13 h265parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:1
#16 capsfilter caps=audio/x-raw,rate=48000,channels=2
#17 identity name=a_delay role=a_delay signal-handoffs=TRUE
#18 volume volume=1.0
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
#22 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### audio_only / X264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

### audio_only / H264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

### audio_only / H265

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

## jetson

### camlink / X264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! videorate ! video/x-raw,framerate=60/1 ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! video/x-raw(memory:NVMM),width=1920,height=1080 ! nvvidconv ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 videorate
#4 capsfilter caps=video/x-raw,framerate=60/1
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#7 queue
#8 nvvidconv interpolation-method=5
#9 capsfilter caps=video/x-raw(memory:NVMM),width=1920,height=1080
#10 nvvidconv
#11 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#12 h264parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 alsasrc role=audio_source device=hw:2
#15 identity name=a_delay role=a_delay signal-handoffs=TRUE
#16 volume volume=1.0
#17 audioconvert
#18 voaacenc role=audio_encoder bitrate=128000
#19 aacparse
#20 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 0
```

</details>

### camlink / H264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=ptsfixup signal-handoffs=TRUE ! identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE ! identity name=v_delay signal-handoffs=TRUE ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! video/x-raw(memory:NVMM),width=1920,height=1080 ! nvv4l2h264enc name=venc_bps control-rate=1 maxperf-enable=true insert-sps-pps=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 videorate
#7 capsfilter caps=video/x-raw,framerate=60/1
#8 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#9 queue
#10 nvvidconv interpolation-method=5
#11 capsfilter caps=video/x-raw(memory:NVMM),width=1920,height=1080
#12 nvv4l2h264enc name=venc_bps role=encoder control-rate=1 maxperf-enable=true insert-sps-pps=true
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### camlink / H265

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! identity name=ptsfixup signal-handoffs=TRUE ! identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE ! identity name=v_delay signal-handoffs=TRUE ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! video/x-raw(memory:NVMM),width=1920,height=1080 ! nvv4l2h265enc name=venc_bps control-rate=1 qp-range=28,50:0,36:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 identity name=ptsfixup role=ptsfixup signal-handoffs=TRUE
#4 identity drop-buffer-flags=GST_BUFFER_FLAG_DROPPABLE
#5 identity name=v_delay role=v_delay signal-handoffs=TRUE
#6 videorate
#7 capsfilter caps=video/x-raw,framerate=60/1
#8 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#9 queue
#10 nvvidconv interpolation-method=5
#11 capsfilter caps=video/x-raw(memory:NVMM),width=1920,height=1080
#12 nvv4l2h265enc name=venc_bps role=encoder control-rate=1 qp-range=28,50:0,36:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true
#13 h265parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### v4l_mjpeg / X264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! image/jpeg,width=1920,height=1080,framerate=60/1 ! identity name=v_delay signal-handoffs=TRUE ! nvv4l2decoder mjpeg=1 enable-max-performance=true ! nvvidconv ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 nvv4l2decoder mjpeg=1 enable-max-performance=true
#6 nvvidconv
#7 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#8 queue
#9 nvvidconv interpolation-method=5
#10 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#11 h264parse config-interval=-1
#12 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#13 alsasrc role=audio_source device=hw:2
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 0
13 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### v4l_mjpeg / H264

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! image/jpeg,width=1920,height=1080,framerate=60/1 ! identity name=v_delay signal-handoffs=TRUE ! nvv4l2decoder mjpeg=1 enable-max-performance=true ! nvvidconv ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h264enc name=venc_bps control-rate=1 maxperf-enable=true insert-sps-pps=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 nvv4l2decoder mjpeg=1 enable-max-performance=true
#6 nvvidconv
#7 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#8 queue
#9 nvvidconv interpolation-method=5
#10 nvv4l2h264enc name=venc_bps role=encoder control-rate=1 maxperf-enable=true insert-sps-pps=true
#11 h264parse config-interval=-1
#12 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#13 alsasrc role=audio_source device=hw:2
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 0
13 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### v4l_mjpeg / H265

```text
mpegtsmux name=mux ! appsink name=appsink  v4l2src ! image/jpeg,width=1920,height=1080,framerate=60/1 ! identity name=v_delay signal-handoffs=TRUE ! nvv4l2decoder mjpeg=1 enable-max-performance=true ! nvvidconv ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h265enc name=venc_bps control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 v4l2src role=video_source
#3 capsfilter caps=image/jpeg,width=1920,height=1080,framerate=60/1
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 nvv4l2decoder mjpeg=1 enable-max-performance=true
#6 nvvidconv
#7 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#8 queue
#9 nvvidconv interpolation-method=5
#10 nvv4l2h265enc name=venc_bps role=encoder control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true
#11 h265parse config-interval=-1
#12 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#13 alsasrc role=audio_source device=hw:2
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 0
13 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### libuvc_h264 / X264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h264,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! nvv4l2decoder ! nvvidconv interpolation-method=5 ! video/x-raw,width=1920,height=1080 ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h264,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 nvv4l2decoder
#6 nvvidconv interpolation-method=5
#7 capsfilter caps=video/x-raw,width=1920,height=1080
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 nvvidconv interpolation-method=5
#12 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### libuvc_h264 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h264,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! nvv4l2decoder ! nvvidconv interpolation-method=5 ! video/x-raw,width=1920,height=1080 ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h264enc name=venc_bps control-rate=1 maxperf-enable=true insert-sps-pps=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h264,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 nvv4l2decoder
#6 nvvidconv interpolation-method=5
#7 capsfilter caps=video/x-raw,width=1920,height=1080
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 nvvidconv interpolation-method=5
#12 nvv4l2h264enc name=venc_bps role=encoder control-rate=1 maxperf-enable=true insert-sps-pps=true
#13 h264parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### libuvc_h264 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h264,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! nvv4l2decoder ! nvvidconv interpolation-method=5 ! video/x-raw,width=1920,height=1080 ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h265enc name=venc_bps control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h264,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 nvv4l2decoder
#6 nvvidconv interpolation-method=5
#7 capsfilter caps=video/x-raw,width=1920,height=1080
#8 identity name=v_delay role=v_delay signal-handoffs=TRUE
#9 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#10 queue
#11 nvvidconv interpolation-method=5
#12 nvv4l2h265enc name=venc_bps role=encoder control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true
#13 h265parse config-interval=-1
#14 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#15 alsasrc role=audio_source device=hw:2
#16 identity name=a_delay role=a_delay signal-handoffs=TRUE
#17 volume volume=1.0
#18 audioconvert
#19 voaacenc role=audio_encoder bitrate=128000
#20 aacparse
#21 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 0
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 0
```

</details>

### libuvc_h265 / X264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h265,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! nvv4l2decoder ! nvvidconv interpolation-method=5 ! video/x-raw,width=1920,height=1080 ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h265,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 h265parse
#6 nvv4l2decoder
#7 nvvidconv interpolation-method=5
#8 capsfilter caps=video/x-raw,width=1920,height=1080
#9 identity name=v_delay role=v_delay signal-handoffs=TRUE
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 nvvidconv interpolation-method=5
#13 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:2
#17 identity name=a_delay role=a_delay signal-handoffs=TRUE
#18 volume volume=1.0
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
#22 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### libuvc_h265 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h265,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! nvv4l2decoder ! nvvidconv interpolation-method=5 ! video/x-raw,width=1920,height=1080 ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h264enc name=venc_bps control-rate=1 maxperf-enable=true insert-sps-pps=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h265,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 h265parse
#6 nvv4l2decoder
#7 nvvidconv interpolation-method=5
#8 capsfilter caps=video/x-raw,width=1920,height=1080
#9 identity name=v_delay role=v_delay signal-handoffs=TRUE
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 nvvidconv interpolation-method=5
#13 nvv4l2h264enc name=venc_bps role=encoder control-rate=1 maxperf-enable=true insert-sps-pps=true
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:2
#17 identity name=a_delay role=a_delay signal-handoffs=TRUE
#18 volume volume=1.0
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
#22 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### libuvc_h265 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  libuvch264src ! video/x-h265,framerate=60/1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! h265parse ! nvv4l2decoder ! nvvidconv interpolation-method=5 ! video/x-raw,width=1920,height=1080 ! identity name=v_delay signal-handoffs=TRUE ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h265enc name=venc_bps control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  alsasrc device=hw:2 ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 libuvch264src role=video_source
#3 capsfilter caps=video/x-h265,framerate=60/1
#4 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#5 h265parse
#6 nvv4l2decoder
#7 nvvidconv interpolation-method=5
#8 capsfilter caps=video/x-raw,width=1920,height=1080
#9 identity name=v_delay role=v_delay signal-handoffs=TRUE
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 nvvidconv interpolation-method=5
#13 nvv4l2h265enc name=venc_bps role=encoder control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true
#14 h265parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 alsasrc role=audio_source device=hw:2
#17 identity name=a_delay role=a_delay signal-handoffs=TRUE
#18 volume volume=1.0
#19 audioconvert
#20 voaacenc role=audio_encoder bitrate=128000
#21 aacparse
#22 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 0
```

</details>

### rtmp_localhost / X264

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! identity name=v_delay signal-handoffs=TRUE ! h264parse config-interval=-1 ! nvv4l2decoder ! nvvidconv ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  demux.audio ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 h264parse config-interval=-1
#6 nvv4l2decoder
#7 nvvidconv
#8 videorate
#9 capsfilter caps=video/x-raw,framerate=60/1
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 nvvidconv interpolation-method=5
#13 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 aacparse
#17 avdec_aac
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
3:audio -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### rtmp_localhost / H264

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! identity name=v_delay signal-handoffs=TRUE ! h264parse config-interval=-1 ! nvv4l2decoder ! nvvidconv ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h264enc name=venc_bps control-rate=1 maxperf-enable=true insert-sps-pps=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  demux.audio ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 h264parse config-interval=-1
#6 nvv4l2decoder
#7 nvvidconv
#8 videorate
#9 capsfilter caps=video/x-raw,framerate=60/1
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 nvvidconv interpolation-method=5
#13 nvv4l2h264enc name=venc_bps role=encoder control-rate=1 maxperf-enable=true insert-sps-pps=true
#14 h264parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 aacparse
#17 avdec_aac
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
3:audio -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### rtmp_localhost / H265

```text
mpegtsmux name=mux ! appsink name=appsink  rtmpsrc location=rtmp://127.0.0.1/publish/live ! flvdemux name=demux  demux.video ! identity name=v_delay signal-handoffs=TRUE ! h264parse config-interval=-1 ! nvv4l2decoder ! nvvidconv ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h265enc name=venc_bps control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  demux.audio ! aacparse ! avdec_aac ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 rtmpsrc role=video_source location=rtmp://127.0.0.1/publish/live
#3 flvdemux name=demux role=demux
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 h264parse config-interval=-1
#6 nvv4l2decoder
#7 nvvidconv
#8 videorate
#9 capsfilter caps=video/x-raw,framerate=60/1
#10 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#11 queue
#12 nvvidconv interpolation-method=5
#13 nvv4l2h265enc name=venc_bps role=encoder control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true
#14 h265parse config-interval=-1
#15 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#16 aacparse
#17 avdec_aac
#18 identity name=a_delay role=a_delay signal-handoffs=TRUE
#19 volume volume=1.0
#20 audioconvert
#21 voaacenc role=audio_encoder bitrate=128000
#22 aacparse
#23 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3:video -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
3:audio -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 20
20 -> 21
21 -> 22
22 -> 23
23 -> 0
```

</details>

### srt_port_4000 / X264

```text
mpegtsmux name=mux ! appsink name=appsink  udpsrc uri=udp://127.0.0.1:4001 buffer-size=8388608 ! decodebin name=decode  decode. ! identity name=v_delay signal-handoffs=TRUE ! nvvidconv ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  decode. ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 udpsrc role=video_source uri=udp://127.0.0.1:4001 buffer-size=8388608
#3 decodebin name=decode role=decode
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 nvvidconv
#6 videorate
#7 capsfilter caps=video/x-raw,framerate=60/1
#8 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#9 queue
#10 nvvidconv interpolation-method=5
#11 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#12 h264parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
3 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### srt_port_4000 / H264

```text
mpegtsmux name=mux ! appsink name=appsink  udpsrc uri=udp://127.0.0.1:4001 buffer-size=8388608 ! decodebin name=decode  decode. ! identity name=v_delay signal-handoffs=TRUE ! nvvidconv ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h264enc name=venc_bps control-rate=1 maxperf-enable=true insert-sps-pps=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  decode. ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 udpsrc role=video_source uri=udp://127.0.0.1:4001 buffer-size=8388608
#3 decodebin name=decode role=decode
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 nvvidconv
#6 videorate
#7 capsfilter caps=video/x-raw,framerate=60/1
#8 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#9 queue
#10 nvvidconv interpolation-method=5
#11 nvv4l2h264enc name=venc_bps role=encoder control-rate=1 maxperf-enable=true insert-sps-pps=true
#12 h264parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
3 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### srt_port_4000 / H265

```text
mpegtsmux name=mux ! appsink name=appsink  udpsrc uri=udp://127.0.0.1:4001 buffer-size=8388608 ! decodebin name=decode  decode. ! identity name=v_delay signal-handoffs=TRUE ! nvvidconv ! videorate ! video/x-raw,framerate=60/1 ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h265enc name=venc_bps control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  decode. ! identity name=a_delay signal-handoffs=TRUE ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 udpsrc role=video_source uri=udp://127.0.0.1:4001 buffer-size=8388608
#3 decodebin name=decode role=decode
#4 identity name=v_delay role=v_delay signal-handoffs=TRUE
#5 nvvidconv
#6 videorate
#7 capsfilter caps=video/x-raw,framerate=60/1
#8 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#9 queue
#10 nvvidconv interpolation-method=5
#11 nvv4l2h265enc name=venc_bps role=encoder control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true
#12 h265parse config-interval=-1
#13 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#14 identity name=a_delay role=a_delay signal-handoffs=TRUE
#15 volume volume=1.0
#16 audioconvert
#17 voaacenc role=audio_encoder bitrate=128000
#18 aacparse
#19 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 11
11 -> 12
12 -> 13
13 -> 0
3 -> 14
14 -> 15
15 -> 16
16 -> 17
17 -> 18
18 -> 19
19 -> 0
```

</details>

### test_pattern / X264

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! x264enc name=venc_kbps speed-preset=2 key-int-max=60 ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 nvvidconv interpolation-method=5
#8 x264enc name=venc_kbps role=encoder speed-preset=2 key-int-max=60
#9 h264parse config-interval=-1
#10 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#11 audiotestsrc role=audio_source
#12 capsfilter caps=audio/x-raw,channels=2,rate=48000
#13 voaacenc role=audio_encoder bitrate=128000
#14 aacparse
#15 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 0
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
```

</details>

### test_pattern / H264

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h264enc name=venc_bps control-rate=1 maxperf-enable=true insert-sps-pps=true ! h264parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 nvvidconv interpolation-method=5
#8 nvv4l2h264enc name=venc_bps role=encoder control-rate=1 maxperf-enable=true insert-sps-pps=true
#9 h264parse config-interval=-1
#10 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#11 audiotestsrc role=audio_source
#12 capsfilter caps=audio/x-raw,channels=2,rate=48000
#13 voaacenc role=audio_encoder bitrate=128000
#14 aacparse
#15 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 0
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
```

</details>

### test_pattern / H265

```text
mpegtsmux name=mux ! appsink name=appsink  videotestsrc ! video/x-raw,width=1920,height=1080,framerate=60/1 ! queue ! textoverlay name=overlay text='' valignment=top halignment=right font-desc="Monospace, 5" ! queue ! nvvidconv interpolation-method=5 ! nvv4l2h265enc name=venc_bps control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true ! h265parse config-interval=-1 ! queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040 ! mux.  audiotestsrc ! audio/x-raw,channels=2,rate=48000 ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mux.
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 videotestsrc role=video_source
#3 capsfilter caps=video/x-raw,width=1920,height=1080,framerate=60/1
#4 queue
#5 textoverlay name=overlay role=overlay text='' valignment=top halignment=right font-desc="Monospace, 5"
#6 queue
#7 nvvidconv interpolation-method=5
#8 nvv4l2h265enc name=venc_bps role=encoder control-rate=1 qp-range=28,50:0,38:0,50 iframeinterval=60 preset-level=4 maxperf-enable=true EnableTwopassCBR=true insert-sps-pps=true
#9 h265parse config-interval=-1
#10 queue max-size-time=10000000000 max-size-buffers=1000 max-size-bytes=41943040
#11 audiotestsrc role=audio_source
#12 capsfilter caps=audio/x-raw,channels=2,rate=48000
#13 voaacenc role=audio_encoder bitrate=128000
#14 aacparse
#15 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 8
8 -> 9
9 -> 10
10 -> 0
11 -> 12
12 -> 13
13 -> 14
14 -> 15
15 -> 0
```

</details>

### audio_only / X264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

### audio_only / H264

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

### audio_only / H265

```text
alsasrc device=hw:2 ! volume volume=1.0 ! audioconvert ! voaacenc bitrate=128000 ! aacparse ! queue max-size-time=10000000000 max-size-buffers=1000 ! mpegtsmux name=mux ! appsink name=appsink
```

<details>
<summary>Exact builder graph</summary>

```text
# elements (index: factory [name=…] [role=…] props…)
#0 mpegtsmux name=mux role=mux
#1 appsink name=appsink role=program_sink
#2 alsasrc role=audio_source device=hw:2
#3 volume volume=1.0
#4 audioconvert
#5 voaacenc role=audio_encoder bitrate=128000
#6 aacparse
#7 queue max-size-time=10000000000 max-size-buffers=1000
# links (from[:pad] -> to[:pad])
0 -> 1
2 -> 3
3 -> 4
4 -> 5
5 -> 6
6 -> 7
7 -> 0
```

</details>

Generated shapes: 70.
