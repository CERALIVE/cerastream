//! The program-side format tap that keeps a Rockchip MPP encoder on its own
//! buffer pool when the preview `tee` sits in front of it.
//!
//! Split out of [`super::leg`] because it is program-path surgery, not preview
//! wiring: nothing here is ever gated with the preview branch.

use crate::graph::spec::{ElementSpec, GraphSpec};

/// The Rockchip MPP encoders whose program input a bare `tee` silently breaks.
pub const MPP_ENCODERS: [&str; 2] = ["mpph264enc", "mpph265enc"];

/// The pixel format the tap converts to. Load-bearing: it MUST differ from the
/// switch-normalized leg format (`I420`) or `videoconvert` stays in passthrough
/// and allocates nothing, which is exactly the state being fixed. `NV12` is also
/// RK3588's HAL `source_caps_preference` and MPP's native encode format, so the
/// conversion is one the encoder would otherwise do itself.
pub const MPP_TAP_FORMAT: &str = "NV12";

/// Element names on the PROGRAM path — never add these to the preview leg's gated
/// set, or idling the preview would hold a live program element at NULL.
pub const CONVERT_NAME: &str = "program_mpp_convert";
pub const CAPS_NAME: &str = "program_mpp_caps";

/// Re-point `tee -> encoder` through `videoconvert ! video/x-raw,format=NV12` when
/// the program encoder is a Rockchip MPP encoder, and return the element the
/// encoder should be linked from (the `tee` itself for every other encoder).
///
/// `mpph26xenc` can only take its input zero-copy when the buffer comes from the
/// DRM/dmabuf pool it proposes upstream — `gst_mpp_allocator_import_gst_memory()`
/// rejects any memory that is not a dmabuf. `GstTee` never forwards a downstream
/// pool: its allocation-query handler aggregates every src pad and re-adds a NULL
/// pool, dropping both the allocator and the `GstVideoAlignment` that pads 1080
/// rows up to MPP's 16-row-aligned 1088. It does this even with a single src pad.
/// Tapping the preview in front of the encoder therefore costs the program path
/// its import and forces `gst_mpp_enc_convert()`, which asks librga for a
/// per-frame stride-pad blit of a plain system-memory buffer. That blit carries a
/// bare user virtual address, so only RGA2 can serve it, and RGA2 drives a 32-bit
/// MMU: on a board with RAM above the 4 GiB line every blit fails permanently
/// (`RGA_BLIT fail: Invalid argument`, kernel `RGA_MMU unsupported memory larger
/// than 4G!`) and the encoder falls back to a full software frame copy per frame.
///
/// A `videoconvert` with a real format change to do leaves passthrough, so it
/// allocates its output from the encoder's proposed MPP pool and the encoder is
/// back to a zero-copy import with no librga call at all.
pub(crate) fn splice_program_tap(spec: &mut GraphSpec, tee: usize, encoder_factory: &str) -> usize {
    if !MPP_ENCODERS.contains(&encoder_factory) {
        return tee;
    }
    let mut convert = ElementSpec::new("videoconvert");
    convert.name = Some(CONVERT_NAME.to_string());
    let convert = spec.push(convert);
    spec.link(tee, convert);

    let mut caps = ElementSpec::caps(&format!("video/x-raw,format={MPP_TAP_FORMAT}"));
    caps.name = Some(CAPS_NAME.to_string());
    let caps = spec.push(caps);
    spec.link(convert, caps);
    caps
}
