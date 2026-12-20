use super::super::{
    encode::{make, property_error},
    platform_plan::PlatformPlan,
    probe::detect_decoders,
};
use cerastream_core::graph::properties::CheckedPropertyExt;
use cerastream_core::graph::VideoCodec;
use cerastream_hal::{select_decoder, DecoderCodec};
use cerastream_ipc::error::EngineError;
use gst::prelude::*;
use gstreamer as gst;

fn plan(caps: &gst::Caps, platform: PlatformPlan) -> Result<(&'static str, String), EngineError> {
    plan_with(caps, platform, detect_decoders)
}

fn plan_with(
    caps: &gst::Caps,
    platform: PlatformPlan,
    detect: impl FnOnce(DecoderCodec) -> Vec<cerastream_hal::DetectedDecoder>,
) -> Result<(&'static str, String), EngineError> {
    let structure = caps
        .structure(0)
        .ok_or_else(|| EngineError::ParamsInvalid("network input has no codec caps".into()))?;
    let (parser, codec) = match structure.name().as_str() {
        name if name == VideoCodec::H264.info().media_type => {
            (VideoCodec::H264.info().parser_factory, DecoderCodec::H264)
        }
        name if name == VideoCodec::H265.info().media_type => {
            (VideoCodec::H265.info().parser_factory, DecoderCodec::H265)
        }
        "image/jpeg" | "video/mjpeg" => ("jpegparse", DecoderCodec::Mjpeg),
        "audio/mpeg" if matches!(structure.get::<i32>("mpegversion"), Ok(2 | 4)) => {
            return Ok(("aacparse", "avdec_aac".into()));
        }
        // A transport stream holds whole packets already, and opusparse refuses valid 5.1 ones.
        "audio/x-opus" => return Ok(("identity", "opusdec".into())),
        _ => {
            return Err(EngineError::ParamsInvalid(format!(
                "unsupported network input caps: {caps}"
            )))
        }
    };
    let decoder = select_decoder(codec, &detect(codec), platform.kind)
        .map_err(|error| EngineError::ParamsInvalid(format!("decoder-unavailable: {error}")))?;
    Ok((parser, decoder.element))
}

pub(super) fn link_pad(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    dest: &gst::Pad,
    platform: PlatformPlan,
) -> Result<(), EngineError> {
    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
    let expose = |decoded: &gst::Pad| {
        decoded
            .link(dest)
            .map(|_| ())
            .map_err(|error| EngineError::Internal(format!("link decoded pad: {error}")))
    };
    let feed = |sink: &gst::Pad| {
        pad.link(sink)
            .map(|_| ())
            .map_err(|error| EngineError::Internal(format!("link encoded pad: {error}")))
    };
    decode(pipeline.upcast_ref(), &caps, platform, None, expose, feed)
}

/// Build the declared decoder for `caps` in `bin`: `expose` takes its output before
/// `feed` may send it anything.
pub(super) fn decode(
    bin: &gst::Bin,
    caps: &gst::Caps,
    platform: PlatformPlan,
    name: Option<&str>,
    expose: impl FnOnce(&gst::Pad) -> Result<(), EngineError>,
    feed: impl FnOnce(&gst::Pad) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    let (parser, decoder) = plan(caps, platform)?;
    let parser = make(parser)?;
    let decoder = make(&decoder)?;
    if let Some(name) = name {
        for (element, role) in [(&parser, "parse"), (&decoder, "decode")] {
            element
                .set_property_checked("name", format!("{name}_{role}"))
                .map_err(property_error)?;
        }
    }
    let sink = parser
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("declared parser has no sink".into()))?;
    let source = decoder
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("declared decoder has no source".into()))?;
    bin.add_many([&parser, &decoder])
        .map_err(|error| EngineError::Internal(format!("add declared decode: {error}")))?;
    let result = (|| {
        super::super::encode::link(&parser, &decoder)?;
        expose(&source)?;
        decoder
            .sync_state_with_parent()
            .map_err(|error| EngineError::Internal(format!("sync decoder: {error}")))?;
        parser
            .sync_state_with_parent()
            .map_err(|error| EngineError::Internal(format!("sync parser: {error}")))?;
        feed(&sink)
    })();
    if result.is_err() {
        let _ = parser.set_state(gst::State::Null);
        let _ = decoder.set_state(gst::State::Null);
        let _ = bin.remove_many([&parser, &decoder]);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_hal::HardwareKind;
    use std::str::FromStr;
    use std::time::{Duration, Instant};

    #[test]
    fn declared_video_never_falls_back_or_phantom_selects() {
        use cerastream_hal::{DecoderClass, DetectedDecoder};
        gst::init().unwrap();
        for (caps, parser, factory) in [
            ("video/x-h264", "h264parse", "mppvideodec"),
            ("video/x-h265", "h265parse", "mppvideodec"),
            ("image/jpeg", "jpegparse", "mppjpegdec"),
        ] {
            let caps = gst::Caps::from_str(caps).unwrap();
            assert_eq!(
                plan_with(&caps, PlatformPlan::new(HardwareKind::Rk3588), |_| vec![
                    DetectedDecoder::new(factory, DecoderClass::Hardware, 64)
                ])
                .unwrap(),
                (parser, factory.into())
            );
            assert!(matches!(
                plan_with(&caps, PlatformPlan::new(HardwareKind::Rk3588), |_| vec![
                    DetectedDecoder::new("software", DecoderClass::Software, 512)
                ]),
                Err(EngineError::ParamsInvalid(_))
            ));
            assert!(matches!(
                plan_with(&caps, PlatformPlan::new(HardwareKind::Rk3588), |_| vec![]),
                Err(EngineError::ParamsInvalid(_))
            ));
        }
    }

    #[test]
    fn aac_and_opus_are_explicit_and_other_audio_is_refused() {
        gst::init().unwrap();
        for (caps, parser, decoder) in [
            ("audio/mpeg,mpegversion=2", "aacparse", "avdec_aac"),
            ("audio/mpeg,mpegversion=4", "aacparse", "avdec_aac"),
            ("audio/x-opus", "identity", "opusdec"),
        ] {
            assert_eq!(
                plan(
                    &gst::Caps::from_str(caps).unwrap(),
                    PlatformPlan::new(HardwareKind::Rk3588)
                )
                .unwrap(),
                (parser, decoder.into())
            );
        }
        for caps in ["audio/mpeg,mpegversion=1", "audio/x-ac3", "audio/x-raw"] {
            assert!(matches!(
                plan(
                    &gst::Caps::from_str(caps).unwrap(),
                    PlatformPlan::new(HardwareKind::Rk3588)
                ),
                Err(EngineError::ParamsInvalid(_))
            ));
        }
    }

    #[test]
    fn opus_sound_is_heard_on_the_island() {
        for encoded in [
            "audio/x-raw,channels=2 ! opusenc",
            "audio/x-raw,channels=6,channel-mask=(bitmask)0x3f ! \
             opusenc bitrate=512000 bitrate-type=cbr",
        ] {
            let loudest = loudest_after_decoding(encoded);
            assert!(loudest > -20.0, "only {loudest} dB came out of {encoded}");
        }
    }

    fn loudest_after_decoding(encoded: &str) -> f64 {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "audiotestsrc num-buffers=50 ! {encoded} name=encoder  \
             level name=level ! fakesink sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let audit = cerastream_core::graph::Rk3588PipelineAudit::install(&pipeline);
        let [encoder, level] = ["encoder", "level"].map(|name| pipeline.by_name(name).unwrap());
        decode(
            pipeline.upcast_ref(),
            &gst::Caps::from_str("audio/x-opus,channel-mapping-family=0").unwrap(),
            PlatformPlan::new(HardwareKind::Rk3588),
            None,
            |decoded| {
                decoded.link(&level.static_pad("sink").unwrap()).unwrap();
                Ok(())
            },
            |sink| {
                encoder.static_pad("src").unwrap().link(sink).unwrap();
                Ok(())
            },
        )
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut loudest = f64::NEG_INFINITY;
        let bus = pipeline.bus().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let ended = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(message) = bus.timed_pop(gst::ClockTime::try_from(left).unwrap()) else {
                break Err("the sound does not end".to_string());
            };
            match message.view() {
                gst::MessageView::Eos(_) => break Ok(()),
                gst::MessageView::Error(error) => break Err(error.error().to_string()),
                gst::MessageView::Element(element) => {
                    let peak = element.structure().and_then(|s| {
                        let peaks = s.get::<gst::glib::ValueArray>("peak").ok()?;
                        peaks.first()?.get::<f64>().ok()
                    });
                    loudest = peak.map_or(loudest, |peak| loudest.max(peak));
                }
                _ => {}
            }
        };
        pipeline.set_state(gst::State::Null).unwrap();
        ended.unwrap();
        audit.violation().unwrap();
        loudest
    }

    #[test]
    fn only_island_srt_uses_declared_decoders() {
        use super::super::srt_unit::{SrtInput, SrtUnit};
        gst::init().unwrap();
        for platform in [
            HardwareKind::Generic,
            HardwareKind::N100,
            HardwareKind::Jetson,
            HardwareKind::Rk3588,
        ] {
            let unit = SrtUnit::build(&SrtInput {
                port: 4001,
                plan: PlatformPlan::new(platform),
                audio: false,
                codec: None,
                refuse_start: Default::default(),
            })
            .unwrap();
            SrtUnit::announce(
                &unit,
                "video_0_0041",
                &gst::Caps::from_str("video/x-h264").unwrap(),
            );
            let factories: Vec<String> = unit
                .iterate_recurse()
                .into_iter()
                .filter_map(|element| Some(element.unwrap().factory()?.name().to_string()))
                .collect();
            for expected in ["srtsrc", "tsdemux"] {
                assert!(factories.iter().any(|f| f == expected), "{factories:?}");
            }
            assert_eq!(
                factories.iter().any(|factory| factory == "decodebin"),
                platform != HardwareKind::Rk3588,
                "{platform:?}: {factories:?}"
            );
            unit.set_state(gst::State::Null).unwrap();
        }
    }
}
