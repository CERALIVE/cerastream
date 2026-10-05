<!-- Moved verbatim from AGENTS.md on 2026-10-05 by lean-rules-docs-landing-latam -->

## PREVIEW TEE vs. MPP ENCODER POOL (RK3588 librga stride pad, 2026-07-27) [EXISTS]

`mpph264enc`/`mpph265enc` propose a DRM/dmabuf pool upstream whose
`GstVideoAlignment` pads 1080 rows to MPP's 16-row-aligned 1088, and they can only
take input zero-copy from it — `gst_mpp_allocator_import_gst_memory()` returns NULL
for any memory that is not a dmabuf.

**A `tee` never forwards a downstream pool.** `gst_tee_sink_query` aggregates the
allocation query across every src pad, keeps only size/min-buffers, and re-adds a
NULL pool — deliberately, since one pool cannot be shared by two branches. It does
this even with a single src pad. So splicing the preview tap in front of the program
encoder silently cost the program path its import: the encoder fell into
`gst_mpp_enc_convert()` and asked librga for a per-frame `1920x1080 -> 1920x1088`
stride-pad blit of plain system memory. That blit carries a bare user virtual address
(no dmabuf fd), which only RGA2 can serve, and RGA2 drives a 32-bit MMU — so on a
board with RAM above the 4 GiB line it failed permanently (`RgaBlit RGA_BLIT fail:
Invalid argument` + kernel `RGA_MMU unsupported memory larger than 4G!`) and the
encoder fell back to a full software frame copy per frame. Measured on the Rock 5B+:
13 497 `RGA_BLIT fail` lines / 54 003 journal lines in 136 s of streaming.

This is **source-independent**. Every capture leg is switch-normalized to
system-memory I420 (`OUTPUT_CAPS` / `leg_output_caps`) before the encoder, so the HDMI,
UVC-H.264, USB-MJPEG and test-pattern paths all reach the encoder the same way.

`preview::mpp_tap::splice_program_tap` re-points `tee -> encoder` through
`videoconvert ! video/x-raw,format=NV12` when the program encoder is an MPP encoder.
The **format change is load-bearing**: only a non-passthrough `videoconvert` allocates
its output, and it allocates from the encoder's own proposed MPP pool, which restores
the zero-copy import and removes the librga call entirely. `NV12` is also the HAL's
RK3588 `source_caps_preference` and MPP's native encode format. Verified on the board
with the real service: `RGA_BLIT fail` 13 497 → **0**, and `rga_api version` (printed
once per process on librga's first use) 1 → **0**, i.e. librga is never entered at all.

Evidence: [`docs/notes/hardware-validation.md`](../notes/hardware-validation.md) §3.2.

