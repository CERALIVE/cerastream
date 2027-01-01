//! Account for voaacenc's unreported 1,600 samples of leading audio.

use super::*;
use gstreamer_audio::{prelude::AudioEncoderExt, AudioClippingMeta, AudioEncoder};

// All program tracks use 48 kHz. Leave one nanosecond for the encoder's
// rounded frame boundaries before the mux truncates them to 90 kHz ticks.
const LEAD_NS: i64 = 1_600 * 1_000_000_000 / 48_000 - 1;

pub(super) fn install(encoder: &gst::Element, parser: &gst::Element) -> Result<(), EngineError> {
    let missing = || EngineError::Internal("missing AAC encoder or parser pad".into());
    let encoder = encoder
        .dynamic_cast_ref::<AudioEncoder>()
        .ok_or_else(missing)?
        .downgrade();
    let output = parser.static_pad("src").ok_or_else(missing)?.downgrade();
    // Inspect the first access unit before aacparse can consume clipping
    // metadata. Lookahead is only known after format negotiation.
    parser
        .static_pad("sink")
        .ok_or_else(missing)?
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let (Some(encoder), Some(output), Some(buffer)) =
                (encoder.upgrade(), output.upgrade(), info.buffer())
            {
                let clipped = buffer
                    .meta::<AudioClippingMeta>()
                    .is_some_and(|m| m.start().value() > 0);
                if !clipped && encoder.lookahead() == 0 {
                    // Shift the segment once, separately from user delay.
                    // The mux clips pre-zero packets instead of pinning
                    // several timestamps to zero.
                    output.set_offset(-LEAD_NS);
                }
            }
            gst::PadProbeReturn::Remove
        })
        .ok_or_else(missing)?;
    Ok(())
}
