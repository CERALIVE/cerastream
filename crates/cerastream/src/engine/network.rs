//! Network-ingest (RTMP/SRT) leg assembly and embedded-audio splicing, extracted
//! from the engine facade (E5, no behavior change).

use std::str::FromStr;
use std::sync::Arc;

use super::encode::property_error;
use cerastream_core::graph::properties::{apply_properties, CheckedPropertyExt};
use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use cerastream_core::graph::{self, AudioCodec, ElementSpec, SourceKind};
use cerastream_core::sources::{srt_ingest_uri, InputKind, SRT_INGEST_DEFAULT_PORT};
use cerastream_core::switching::DEFAULT_AUDIO_CAPS;
use cerastream_hal::platform::{Provider, Slot};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::AudioConfig;

use crate::audio::{resolve_audio_plan, AudioPlan};

use super::audio::{make_audio_encode_pair, make_program_level, resolve_audio_codec};
use super::encode::{link, make, make_from_spec, set_audio_delay_signed};
use super::platform_plan::PlatformPlan;
use super::probe::{network_input_codec_token, NetworkCodecCell};
use super::AUDIO_DELAY_ELEMENT;
mod declared;
pub(in crate::engine) mod gateway;
pub(in crate::engine) mod late_h265;
pub(in crate::engine) mod paced_reader;
#[cfg(test)]
#[path = "tests/rtmp_ingest.rs"]
mod rtmp_ingest_tests;
mod rtmp_line;
mod rtmp_reader;
pub(in crate::engine) mod srt_unit;
pub(in crate::engine) mod standby;

type PadLinker = dyn Fn(&gst::Pipeline, &gst::Pad, &gst::Pad) -> Result<(), EngineError>;
pub(super) const INGEST_ENDED: &str = "cerastream-ingest-ended";

/// An unconsumed track must not return `not-linked` to the demuxer.
/// The first audio buffer can arrive before there is a video pad to link.
pub(super) fn drain(pad: &gst::Pad) -> Option<gst::PadProbeId> {
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        |_, _| gst::PadProbeReturn::Drop,
    )
}

fn decode_path(
    plan: PlatformPlan,
) -> impl Fn(&gst::Pipeline, &gst::Pad, &gst::Pad) -> Result<(), EngineError> {
    let declared = match plan.provider(Slot::NetworkDecode) {
        Ok(Provider::Element(_)) => true,
        Ok(Provider::Autoplug) => false,
        _ => unreachable!("every built-in NetworkDecode slot declares a demuxer or autoplug"),
    };
    move |pipeline, pad, dest| {
        if declared {
            declared::link_pad(pipeline, pad, dest, plan)
        } else {
            link_dynamic_source_pad(pipeline, pad, dest)
        }
    }
}

/// Whether to route a network source's embedded audio into the program mux — the
/// resolved [`AudioPlan::NetworkEmbedded`] case (network ingest + `default`/omitted
/// mode + no configured device). An explicit device routes the ALSA leg; `none`
/// suppresses audio entirely.
pub(crate) fn network_embedded_audio_enabled(
    kind: &InputKind,
    audio: Option<&AudioConfig>,
) -> bool {
    let is_network = matches!(kind, InputKind::RtmpLocalhost | InputKind::SrtIngest { .. });
    if let Some(inputs) = audio.and_then(|audio| audio.inputs.as_ref()) {
        return is_network && inputs.iter().any(super::audio_mix::may_read_embedded);
    }
    matches!(
        resolve_audio_plan(
            audio.and_then(|a| a.mode),
            audio.and_then(|a| a.device.as_deref()),
            is_network,
        ),
        Ok(AudioPlan::NetworkEmbedded)
    )
}

/// The engine-default audio encode chain for a network embedded-audio branch: the
/// codec's encoder + parser factories, resolved through the same
/// [`graph::builder::audio_encoder_element`] authority the ALSA path uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetworkAudioBranch {
    pub(crate) encoder: &'static str,
    pub(crate) parser: &'static str,
}

pub(crate) fn resolve_network_audio_branch(audio: Option<&AudioConfig>) -> NetworkAudioBranch {
    let codec = resolve_audio_codec(audio.and_then(|a| a.codec.as_deref()));
    NetworkAudioBranch {
        encoder: graph::builder::audio_encoder_element(codec, false),
        parser: match codec {
            AudioCodec::Opus => "opusparse",
            AudioCodec::Aac => "aacparse",
        },
    }
}

/// Media kind of a demuxer src pad, classified by pad name (flvdemux `video`/
/// `audio`, tsdemux `video_…`/`audio_…`) then by caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NetworkMedia {
    Video,
    Audio,
    Unknown,
}

pub(crate) fn network_pad_media(pad: &gst::Pad) -> NetworkMedia {
    let name = pad.name();
    if name.starts_with("video") {
        return NetworkMedia::Video;
    }
    if name.starts_with("audio") {
        return NetworkMedia::Audio;
    }
    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
    match caps.structure(0).map(gst::structure::StructureRef::name) {
        Some(n) if n.starts_with("video/") => NetworkMedia::Video,
        Some(n) if n.starts_with("audio/") => NetworkMedia::Audio,
        _ => NetworkMedia::Unknown,
    }
}

/// Whether the first structure of `caps` is a raw (already-decoded) media type.
pub(crate) fn caps_is_raw(caps: &gst::Caps) -> bool {
    caps.structure(0).is_some_and(|s| {
        let name = s.name();
        name.starts_with("video/x-raw") || name.starts_with("audio/x-raw")
    })
}

/// The same source and demuxer for a short read and a program.
pub(super) fn reader_head(kind: &InputKind) -> Result<(gst::Element, gst::Element), EngineError> {
    if let InputKind::SrtIngest { port } = kind {
        let reader =
            paced_reader::PacedReader::wrap(&srt_source(*port)?, paced_reader::REDIAL_WAIT)?;
        return Ok((reader.upcast(), make("tsdemux")?));
    }
    if !matches!(kind, InputKind::RtmpLocalhost) {
        return Err(EngineError::Internal(
            "network ingest called with a non-network kind".to_string(),
        ));
    }
    let reader = rtmp_reader::RtmpReader::wrap(&rtmp_source()?)?;
    Ok((reader.upcast(), make("flvdemux")?))
}

fn rtmp_source() -> Result<gst::Element, EngineError> {
    let src = make("rtmp2src")?;
    src.set_property_from_str_checked("location", "rtmp://127.0.0.1/publish/live")
        .map_err(property_error)?;
    #[cfg(test)]
    match rtmp_ingest_tests::h265::PORT.load(std::sync::atomic::Ordering::Acquire) {
        0 => {}
        test_port => src.set_property("port", i32::from(test_port)),
    }
    Ok(src)
}

/// This graph is given up: its RTMP reader must not dial again while it is taken down.
pub(super) fn stop_redials(pipeline: &gst::Pipeline) {
    if let Some(reader) = rtmp_reader::reader_of(pipeline) {
        reader.retire();
    }
}

/// An `srtsrc` CALLER pulling the pinned loopback MediaMTX URI: `auto-reconnect` on and
/// `wait-for-connection` off, so the reader keeps dialing while nobody publishes. It
/// does not wait between redials, so it belongs in a [`paced_reader::PacedReader`].
pub(crate) fn srt_source(port: u16) -> Result<gst::Element, EngineError> {
    #[cfg(test)]
    let port = match super::srt_ingest_standby_tests::match_network::PORT
        .load(std::sync::atomic::Ordering::Acquire)
    {
        0 => port,
        test_port => test_port,
    };
    let src = make("srtsrc")?;
    for (name, value) in [
        ("uri", srt_ingest_uri(port).as_str()),
        ("mode", "caller"),
        ("auto-reconnect", "true"),
        ("wait-for-connection", "false"),
    ] {
        src.set_property_from_str_checked(name, value)
            .map_err(property_error)?;
    }
    Ok(src)
}

pub(crate) fn network_video_branch_plan(caps: &str, plan: PlatformPlan) -> Vec<ElementSpec> {
    let normalize = match plan.provider(Slot::Normalize) {
        Ok(Provider::Element(decl)) => decl,
        _ => unreachable!("every built-in Normalize slot declares an element"),
    };
    let convert = graph::normalization::scaler(normalize.factory);
    let scale = normalize
        .needs_scaler
        .then(|| graph::normalization::scaler("videoscale"));
    let mut chain = vec![convert];
    chain.extend(scale);
    chain.extend([
        // A returning publisher must not be preceded by a copy of its last frame for
        // every frame of the gap.
        ElementSpec::new("videorate")
            .prop("skip-to-first", "true")
            .prop(
                "max-duplication-time",
                standby::LOST_AFTER.as_nanos().to_string(),
            ),
        ElementSpec::caps(caps),
        ElementSpec::new("queue"),
    ]);
    chain
}

/// Pre-build the network video branch into a fresh `fallbackswitch` sink pad
/// (`videoconvert → videoscale → videorate → capsfilter → queue`), returning the
/// branch head's sink pad (where the demux video pad links, after a decode step
/// when compressed), the switch sink pad and the rate adapter.
pub(crate) fn build_network_video_branch(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    caps: &gst::Caps,
    index: usize,
    plan: PlatformPlan,
) -> Result<(gst::Pad, gst::Pad, gst::Element), EngineError> {
    let chain = network_video_branch_plan(&caps.to_string(), plan)
        .iter()
        .map(|spec| {
            let element = make_from_spec(spec)?;
            apply_properties(&element, spec).map_err(property_error)?;
            Ok(element)
        })
        .collect::<Result<Vec<_>, EngineError>>()?;
    for e in &chain {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add network video element: {err}")))?;
    }
    for pair in chain.windows(2) {
        link(&pair[0], &pair[1])?;
    }

    let sink_pad = switch.request_pad_simple("sink_%u").ok_or_else(|| {
        EngineError::Internal("fallbackswitch denied a network video sink pad".to_string())
    })?;
    sink_pad
        .set_property_checked("priority", u32::try_from(index).unwrap_or(u32::MAX))
        .map_err(property_error)?;
    let queue_src = chain[chain.len() - 1]
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("network video queue has no src pad".to_string()))?;
    queue_src
        .link(&sink_pad)
        .map_err(|e| EngineError::Internal(format!("link network video into switch: {e}")))?;
    super::capture_eos::contain(&sink_pad, |pad| {
        if let Some(switch) = pad.parent_element() {
            if let Some(graph) = switch
                .parent()
                .and_then(|p| p.downcast::<gst::Pipeline>().ok())
                .and_then(|p| super::launch_watch::watch(&p))
            {
                graph.ingest_ended(pad);
            }
            let message = gst::message::Element::builder(gst::Structure::new_empty(INGEST_ENDED))
                .src(pad)
                .build();
            let _result = switch.post_message(message);
        }
    });

    let head_sink = chain[0]
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("videoconvert has no sink pad".to_string()))?;
    let rate = chain
        .into_iter()
        .find(|element| element.factory().is_some_and(|f| f.name() == "videorate"))
        .ok_or_else(|| EngineError::Internal("network video branch has no rate adapter".into()))?;
    Ok((head_sink, sink_pad, rate))
}

/// Splice the embedded-audio encode chain into the program mux when a network
/// source's audio pad appears: `(decode when compressed →) audioconvert →
/// audioresample → capsfilter → level → a_delay → encoder → parser → mpegtsmux.sink_%d`. Built
/// lazily on pad-added so a video-only publish never leaves the mux a stalled,
/// buffer-less audio request pad. Returns the mux request sink pad.
///
/// The `level` tap is the ADR-0007 §13 `Active` meter source, and it is not optional
/// here: `meter_mode_for` resolves an ingest start to [`MeterMode::ProgramAudio`],
/// which TAKES THE LEASE and releases the idle sidecar for the whole session. Without
/// a tap on this chain nothing then feeds `StreamingLevelTap`, so the meter goes dark
/// from the first frame to the last — exactly what the shared tail's own test warns
/// about, for the one shape that test never covered.
#[cfg(test)]
pub(crate) fn attach_embedded_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    branch: &NetworkAudioBranch,
    src_pad: &gst::Pad,
    delay_ms: i32,
) -> Result<gst::Pad, EngineError> {
    attach_embedded_audio_with(
        pipeline,
        mux,
        branch,
        src_pad,
        delay_ms,
        &link_dynamic_source_pad,
    )
}

fn attach_embedded_audio_with(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    branch: &NetworkAudioBranch,
    src_pad: &gst::Pad,
    delay_ms: i32,
    link_pad: &PadLinker,
) -> Result<gst::Pad, EngineError> {
    if pipeline.by_name("a_in_embedded_switch").is_some() {
        return super::audio_mix::attach_embedded_mix_audio(pipeline, src_pad, link_pad);
    }
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let capsfilter = make("capsfilter")?;
    let caps = gst::Caps::from_str(DEFAULT_AUDIO_CAPS)
        .map_err(|e| EngineError::Internal(format!("audio caps '{DEFAULT_AUDIO_CAPS}': {e}")))?;
    capsfilter
        .set_property_checked("caps", &caps)
        .map_err(property_error)?;
    let level = make_program_level()?;
    let a_delay = make("identity")?;
    a_delay
        .set_property_checked("name", AUDIO_DELAY_ELEMENT)
        .map_err(property_error)?;
    let (encoder, parser) = make_audio_encode_pair(branch)?;

    for e in [
        &convert,
        &resample,
        &capsfilter,
        &level,
        &a_delay,
        &encoder,
        &parser,
    ] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add embedded audio element: {err}")))?;
        e.sync_state_with_parent()
            .map_err(|err| EngineError::Internal(format!("sync embedded audio element: {err}")))?;
    }
    link(&convert, &resample)?;
    link(&resample, &capsfilter)?;
    link(&capsfilter, &level)?;
    set_audio_delay_signed(pipeline, delay_ms)?;
    link(&level, &a_delay)?;
    link(&a_delay, &encoder)?;
    link(&encoder, &parser)?;

    let mux_sink = mux.request_pad_simple("sink_%d").ok_or_else(|| {
        EngineError::Internal("mpegtsmux denied an embedded audio sink pad".to_string())
    })?;
    let parser_src = parser
        .static_pad("src")
        .ok_or_else(|| EngineError::Internal("audio parser has no src pad".to_string()))?;
    parser_src
        .link(&mux_sink)
        .map_err(|e| EngineError::Internal(format!("link embedded audio into mux: {e}")))?;

    let head_sink = convert
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("audioconvert has no sink pad".to_string()))?;
    link_pad(pipeline, src_pad, &head_sink)?;
    Ok(mux_sink)
}

/// Link a dynamic demuxer src `pad` into `dest` (a branch head sink pad),
/// inserting a `decodebin` decode step first when the pad carries a compressed
/// format (flvdemux audio/video pads); a raw pad links straight through.
pub(crate) fn link_dynamic_source_pad(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    dest: &gst::Pad,
) -> Result<(), EngineError> {
    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
    if caps_is_raw(&caps) {
        pad.link(dest)
            .map_err(|e| EngineError::Internal(format!("link raw source pad: {e}")))?;
        return Ok(());
    }
    let decode = make("decodebin")?;
    pipeline
        .add(&decode)
        .map_err(|e| EngineError::Internal(format!("add audio decodebin: {e}")))?;
    decode
        .sync_state_with_parent()
        .map_err(|e| EngineError::Internal(format!("sync audio decodebin: {e}")))?;
    let decode_sink = decode
        .static_pad("sink")
        .ok_or_else(|| EngineError::Internal("decodebin has no sink pad".to_string()))?;
    pad.link(&decode_sink)
        .map_err(|e| EngineError::Internal(format!("link compressed source pad: {e}")))?;
    let dest = dest.clone();
    decode.connect_pad_added(move |_, decoded| {
        let _ = decoded.link(&dest);
    });
    Ok(())
}

/// An FLV reader starts at zero after waiting for a keyframe. Meanwhile
/// standby has already advanced the switch's running time. Shift both
/// segments by the same amount, leaving timestamps and A/V skew intact.
#[derive(Default)]
pub(super) struct RtmpOrigin(std::sync::OnceLock<i64>);

impl RtmpOrigin {
    pub(super) fn align(&self, graph: &impl IsA<gst::Element>, pad: &gst::Pad) {
        let offset = self.0.get_or_init(|| {
            graph
                .current_running_time()
                .map_or(0, |now| now.nseconds() as i64)
        });
        pad.set_offset(*offset);
    }
}

/// Realize a network ingest source (rtmp/srt) onto the program pipeline: add the
/// source + demuxer, pre-build the video branch into a fresh switch sink pad, and
/// install a demuxer `pad-added` handler routing the dynamic video pad into that
/// branch and — in embedded-audio mode — the dynamic audio pad into a lazily-built
/// encode chain terminating in an `mpegtsmux` request pad. Returns the switch sink
/// pad (the pad of leg `id`). The handler weak-holds the pipeline so the closure never
/// forms a parent-child reference cycle with it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn splice_network_leg(
    pipeline: &gst::Pipeline,
    switch: &gst::Element,
    mux: &gst::Element,
    id: SourceKind,
    kind: &InputKind,
    caps: &gst::Caps,
    index: usize,
    audio: Option<NetworkAudioBranch>,
    audio_delay_ms: Arc<Mutex<i32>>,
    codec_cell: Option<Arc<NetworkCodecCell>>,
    plan: PlatformPlan,
) -> Result<(gst::Pad, Option<standby::SrtLeg>), EngineError> {
    let id = id.as_str().to_string();
    let srt_input = |port| srt_unit::SrtInput {
        port,
        plan,
        audio: audio.is_some(),
        codec: codec_cell.clone(),
        #[cfg(test)]
        refuse_start: Arc::default(),
    };
    if let InputKind::SrtIngest { port } = kind {
        let (video, switch_pad, rate) =
            build_network_video_branch(pipeline, switch, caps, index, plan)?;
        let input = srt_input(*port);
        let srt = standby::SrtLeg::splice(pipeline, switch, id, input, video, rate)?;
        return Ok((switch_pad, Some(srt)));
    }
    let link_pad = decode_path(plan);
    let (source, demux) = reader_head(kind)?;
    for e in [&source, &demux] {
        pipeline
            .add(e)
            .map_err(|err| EngineError::Internal(format!("add network source element: {err}")))?;
    }
    link(&source, &demux)?;

    let (video_head, switch_pad, rate) =
        build_network_video_branch(pipeline, switch, caps, index, plan)?;
    if let Some(reader) = source.downcast_ref::<rtmp_reader::RtmpReader>() {
        reader.keep_instead(late_h265::Instead {
            id,
            input: srt_input(SRT_INGEST_DEFAULT_PORT),
            demux: demux.clone(),
            switch: switch.clone(),
            mux: mux.clone(),
            video: video_head.clone(),
            rate,
            audio,
            audio_delay_ms: Arc::clone(&audio_delay_ms),
        });
    }

    let pipeline_weak = pipeline.downgrade();
    let mux = mux.clone();
    let origin = RtmpOrigin::default();
    demux.connect_pad_added(move |_demux, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        origin.align(&pipeline, pad);
        match network_pad_media(pad) {
            NetworkMedia::Video => {
                // `flvdemux` exposes the ENCODED video pad directly, so its caps
                // ARE the pre-decode codec.
                if let Some(cell) = codec_cell.as_ref() {
                    let pad_caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                    if let Some(token) = network_input_codec_token(&pad_caps) {
                        cell.resolve(token);
                    }
                }
                if let Err(e) = link_pad(&pipeline, pad, &video_head) {
                    cerastream_core::jlog!(Error, "network video pad link failed: {e}");
                    if plan.sealed() {
                        gst::element_error!(pipeline, gst::StreamError::Decode, ("{e}"));
                    }
                }
            }
            NetworkMedia::Audio => {
                let Some(branch) = audio.as_ref() else {
                    drain(pad);
                    return;
                };
                let delay_ms = audio_delay_ms.lock();
                if let Err(e) =
                    attach_embedded_audio_with(&pipeline, &mux, branch, pad, *delay_ms, &link_pad)
                {
                    cerastream_core::jlog!(Error, "embedded audio pad link failed: {e}");
                    if plan.sealed() {
                        gst::element_error!(pipeline, gst::StreamError::Decode, ("{e}"));
                    }
                }
            }
            NetworkMedia::Unknown => {
                drain(pad);
            }
        }
    });

    Ok((switch_pad, None))
}
