# Passthrough golden fixtures

Reference gst-launch pipelines for the same-codec **passthrough** graphs
(`graph::build_passthrough`, Todo 16): a compressed UVC capture muxed straight
into the program with **no decoder and no encoder** —
`source → h26xparse(config-interval=-1) → queue → mpegtsmux → appsink`.

| Fixture | Source | Program |
|---------|--------|---------|
| `h264_passthrough_libuvch264` | `libuvch264src` @ 1080p30, `video/x-h264` | MPEG-TS, H.264 passthrough |
| `h265_passthrough_libuvch264` | `libuvch264src` @ 1080p30, `video/x-h265` | MPEG-TS, H.265 passthrough |

Unlike `../pipelines/` (the frozen 126-entry ceracoder corpus), these are
**authored for the cerastream builder**, not copied from ceracoder. They are
compared against `graph::build_passthrough` output by
`crates/cerastream-core/tests/passthrough_fixtures.rs` via the normalized graph
signature. Update them together with the builder if the passthrough graph shape
changes deliberately; they are not covered by the `fixtures.sha256` integrity
guard (that guard is the ceracoder corpus only).
