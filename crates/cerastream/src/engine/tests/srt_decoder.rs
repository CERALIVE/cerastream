//! Match a sampled picture to the decoder feeding the SRT branch before scaling.
use super::{gst, SrtUnit};
use gst::prelude::*;
use parking_lot::Mutex;
use std::sync::Arc;

pub(super) fn stream(pad: &gst::Pad) -> Option<gst::Seqnum> {
    Some(pad.sticky_event::<gst::event::StreamStart>(0)?.seqnum())
}

#[derive(Debug, PartialEq)]
struct Decoded {
    unit: String,
    stream: gst::Seqnum,
    factory: String,
    caps: gst::Caps,
}

fn linked(inlet: &gst::Pad) -> Option<Decoded> {
    let output = inlet.peer()?.downcast::<gst::GhostPad>().ok()?;
    let unit = output.parent_element()?.downcast::<SrtUnit>().ok()?;
    let decoded = output.target()?.downcast::<gst::GhostPad>().ok()?;
    let src = decoded.target()?;
    let decoder = src.parent_element()?;
    let sink = decoder.static_pad("sink")?;
    let encoded = sink.current_caps()?;
    let seq = stream(inlet)?;
    let caps = src.current_caps()?;
    if !encoded.is_fixed()
        || encoded.structure(0)?.name() != "video/x-h264"
        || sink.peer().is_none()
        || decoder.static_pad("src")? != src
        || stream(&src)? != seq
        || inlet.current_caps()? != caps
    {
        return None;
    }
    Some(Decoded {
        unit: unit.name().to_string(),
        stream: seq,
        factory: decoder.factory()?.name().to_string(),
        caps,
    })
}

#[derive(Clone, Default)]
pub(super) struct Readers(Arc<Mutex<Vec<Option<Decoded>>>>);

impl Readers {
    pub(super) fn watch(&self, unit: &SrtUnit) {
        // This inlet survives reader replacement. A new unit can push before
        // the session publishes it, so follow the link, never the engine lock.
        let inlet = unit.output("video").unwrap().peer().unwrap();
        let records = Arc::clone(&self.0);
        inlet
            .add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
                let frame = linked(pad);
                let mut seen = records.lock();
                // Two distinct readers are expected. Retain a third as a failure.
                if seen.len() < 3 && seen.last() != Some(&frame) {
                    seen.push(frame);
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
    }

    pub(super) fn expected(
        &self,
        sample: Option<gst::Seqnum>,
        feed: Feed,
        canvas: (u32, u32),
    ) -> gst::Caps {
        let required = std::env::var_os("CERASTREAM_TEST_EXPECT_H264_DECODER");
        let required = required
            .as_deref()
            .map(|s| s.to_str().expect("UTF-8 factory"));
        let seen = self.0.lock();
        let reader = select(&seen, sample, feed).unwrap_or_else(|| {
            panic!("missing, stale or ambiguous {feed:?} decoder: {sample:?} {seen:?}")
        });
        eprintln!("SRT {feed:?} {reader:?}");
        let profile = profile(reader, feed, required).unwrap_or_else(|| {
            panic!("unexpected {feed:?} decoder or caps: {reader:?}, required {required:?}")
        });
        caps(profile, canvas, feed.color())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Feed {
    Wide,
    PortraitSd,
    PortraitHd,
}

impl Feed {
    fn color(self) -> &'static str {
        match self {
            Self::Wide | Self::PortraitSd => "bt601",
            Self::PortraitHd => "bt709",
        }
    }
}

fn select(seen: &[Option<Decoded>], sample: Option<gst::Seqnum>, feed: Feed) -> Option<&Decoded> {
    let reader = match (feed, seen) {
        (Feed::Wide, [Some(first)]) => first,
        (Feed::PortraitSd | Feed::PortraitHd, [Some(first), Some(next)])
            if first.stream != next.stream && first.unit != next.unit =>
        {
            next
        }
        _ => return None,
    };
    (reader.stream == sample?).then_some(reader)
}

const MONO: &str = "multiview-mode=mono,multiview-flags=(GstVideoMultiviewFlagsSet)0:ffffffff";
const JPEG: &str = "chroma-site=jpeg";
const MPEG2: &str = "chroma-site=mpeg2";

fn caps(metadata: &str, (width, height): (u32, u32), color: &str) -> gst::Caps {
    format!("video/x-raw,format=I420,width={width},height={height},framerate=30/1,pixel-aspect-ratio=1/1,interlace-mode=progressive,colorimetry={color},{metadata}")
        .parse()
        .unwrap()
}

fn profile(reader: &Decoded, feed: Feed, required: Option<&str>) -> Option<&'static str> {
    let metadata = match reader.factory.as_str() {
        "openh264dec" => MONO,
        "avdec_h264" => match feed {
            Feed::Wide => JPEG,
            Feed::PortraitHd => MPEG2,
            // Provisional: retain the strict SD assertion until the hosted
            // 180x320 return supplies its own decoder observation.
            Feed::PortraitSd => JPEG,
        },
        _ => return None,
    };
    let size = match feed {
        Feed::Wide => (320, 180),
        Feed::PortraitSd => (180, 320),
        Feed::PortraitHd => (1080, 1920),
    };
    (required.is_none_or(|name| name == reader.factory)
        && reader.caps.is_fixed()
        && reader.caps == caps(metadata, size, feed.color()))
    .then_some(metadata)
}

#[test]
fn decoder_requires_its_own_exact_negotiated_profile() {
    gst::init().unwrap();
    let raw = "video/x-raw,format=I420,width=320,height=180,framerate=30/1,pixel-aspect-ratio=1/1,interlace-mode=progressive,colorimetry=bt601";
    let mono = "multiview-mode=mono,multiview-flags=(GstVideoMultiviewFlagsSet)0:ffffffff";
    let jpeg = "chroma-site=jpeg";
    let check = |factory: &str, description: String, required| {
        let reader = Decoded {
            unit: "first".into(),
            stream: gst::Seqnum::next(),
            factory: factory.into(),
            caps: description.parse().unwrap(),
        };
        profile(&reader, Feed::Wide, required)
    };
    for (factory, own, other) in [("openh264dec", mono, jpeg), ("avdec_h264", jpeg, mono)] {
        let valid = format!("{raw},{own}");
        assert_eq!(check(factory, valid.clone(), Some(factory)), Some(own));
        assert_eq!(check(factory, valid.clone(), None), Some(own));
        for wrong in ["", "unknown", "avdec_h264", "openh264dec"] {
            if wrong != factory {
                assert_eq!(check(factory, valid.clone(), Some(wrong)), None);
            }
        }
        for invalid in [
            raw.to_string(),
            format!("{raw},{other}"),
            format!("{valid},{other}"),
            valid.replace("bt601", "bt709"),
            valid.replace("320", "180"),
            valid.replace("I420", "NV12"),
            valid.replace("video/x-raw", "video/x-raw(memory:DMABuf)"),
        ] {
            assert_eq!(check(factory, invalid, None), None);
        }
    }
    assert_eq!(
        check("avdec_h264", format!("{raw},chroma-site=mpeg2"), None),
        None
    );
    assert_eq!(
        check("openh264dec", format!("{raw},multiview-mode=mono"), None),
        None
    );
    assert_eq!(check("other", format!("{raw},{mono}"), None), None);
}

#[test]
fn libav_chroma_site_must_match_the_publisher_feed() {
    gst::init().unwrap();
    let raw =
        "video/x-raw,format=I420,framerate=30/1,pixel-aspect-ratio=1/1,interlace-mode=progressive";
    let wide = "width=320,height=180,colorimetry=bt601";
    let hd = "width=1080,height=1920,colorimetry=bt709";
    let jpeg = "chroma-site=jpeg";
    let mpeg2 = "chroma-site=mpeg2";
    for (feed, source, expected, swapped) in [
        (Feed::Wide, wide, jpeg, mpeg2),
        (Feed::PortraitHd, hd, mpeg2, jpeg),
    ] {
        let check = |site| {
            let reader = Decoded {
                unit: "publisher".into(),
                stream: gst::Seqnum::next(),
                factory: "avdec_h264".into(),
                caps: format!("{raw},{source},{site}").parse().unwrap(),
            };
            profile(&reader, feed, Some("avdec_h264"))
        };
        assert_eq!(check(expected), Some(expected));
        assert_eq!(check(swapped), None);
    }
}

#[test]
fn portrait_requires_a_unique_new_reader_and_matching_stream() {
    gst::init().unwrap();
    let old = gst::Seqnum::next();
    let new = gst::Seqnum::next();
    let record = |unit: &str, stream| {
        Some(Decoded {
            unit: unit.into(),
            stream,
            factory: "avdec_h264".into(),
            caps: caps(MPEG2, (1080, 1920), "bt709"),
        })
    };
    let feed = Feed::PortraitHd;
    let first = || record("first", old);
    let next = || record("next", new);
    let seen = [first(), next()];
    assert_eq!(select(&seen, Some(new), feed), seen[1].as_ref());
    assert!(select(&seen, None, feed).is_none());
    assert!(select(&seen, Some(old), feed).is_none());
    for invalid in [
        vec![],
        vec![first()],
        vec![first(), None],
        vec![first(), record("first", new)],
        vec![record("first", new), next()],
        vec![first(), next(), record("another", new)],
    ] {
        assert!(select(&invalid, Some(new), feed).is_none());
    }
}
