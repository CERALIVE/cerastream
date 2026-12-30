//! The original listener recording goes to both decoders, once from byte zero.
use super::*;
use gst::glib::{Checksum, ChecksumType};
use std::io::Write;
#[path = "tracks.rs"]
mod tracks;
use tracks::tracks;

pub(in crate::engine) fn decode(
    bytes: &[u8],
    mut frame: impl FnMut(&gst::CapsRef, &gst::BufferRef),
) {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    let pipeline = gst::parse::launch(
        "filesrc name=input ! tsdemux ! h264parse ! avdec_h264 max-threads=2 ! \
        videoconvert ! video/x-raw,format=I420 ! appsink name=frames sync=false max-buffers=4",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let stop = PipelineStop(pipeline);
    stop.0
        .by_name("input")
        .unwrap()
        .set_property("location", file.path().to_str().unwrap());
    let sink = stop
        .0
        .by_name("frames")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    stop.0.set_state(gst::State::Playing).unwrap();
    while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(10)) {
        let b = sample.buffer().unwrap();
        assert!(!b.flags().intersects(
            gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY
        ));
        frame(sample.caps().unwrap(), b);
    }
    let msg = stop
        .0
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(2),
            &[
                gst::MessageType::Warning,
                gst::MessageType::Error,
                gst::MessageType::Eos,
            ],
        )
        .expect("no decoder EOS");
    assert!(
        matches!(msg.view(), gst::MessageView::Eos(_)) && sink.is_eos(),
        "{msg:?}"
    );
}

fn digest(caps: &gst::CapsRef, b: &gst::BufferRef) -> Vec<u8> {
    use gstreamer_video::{prelude::*, VideoFrameRef, VideoInfo};
    let info = VideoInfo::from_caps(caps).unwrap();
    let image = VideoFrameRef::from_buffer_ref_readable(b, &info).unwrap();
    let mut sum = Checksum::new(ChecksumType::Sha256).unwrap();
    for plane in 0..3 {
        let div = if plane == 0 { 1 } else { 2 };
        let stride = usize::try_from(image.plane_stride()[plane]).unwrap();
        for row in image
            .plane_data(plane.try_into().unwrap())
            .unwrap()
            .chunks_exact(stride)
            .take(info.height() as usize / div)
        {
            sum.update(&row[..info.width() as usize / div]);
        }
    }
    sum.digest()
}

pub(in crate::engine) fn program<T>(
    rec: &Recording,
    mut read: impl FnMut(&gst::CapsRef, &gst::BufferRef) -> T,
) -> Vec<(usize, String, T)> {
    let t = timeline::times(rec);
    for values in [&t.video, &t.audio, &t.pcr] {
        assert!(
            values.len() > 1 && values.windows(2).all(|w| w[1] > w[0]),
            "missing or reversed time: {values:?}"
        );
    }
    let positions = tracks(rec);
    let mut frames = Vec::new();
    let mut hashes = Vec::new();
    decode(rec, |caps, b| {
        let row = caps.structure(0).unwrap();
        let size = format!(
            "{}x{}",
            row.get::<i32>("width").unwrap(),
            row.get::<i32>("height").unwrap()
        );
        frames.push((positions[frames.len()], size, read(caps, b)));
        hashes.push(digest(caps, b));
    });
    assert_eq!(frames.len(), positions.len());
    rec.complete();
    for (i, &start) in rec.starts.iter().enumerate() {
        let end = rec.starts.get(i + 1).copied().unwrap_or(rec.len());
        let graph = &rec.mux[start..end];
        opening::maps(graph);
        let mut n = positions.partition_point(|&p| p < start);
        let first = n;
        decode(graph, |caps, b| {
            assert_eq!(hashes[n], digest(caps, b), "picture {n}, graph {i}");
            n += 1;
        });
        assert!(n > first);
        assert_eq!(n, positions.partition_point(|&p| p < end));
    }
    frames
}

type Phase<'a> = (Range<usize>, usize, &'a str, i32, usize);
pub(in crate::engine) fn verify(
    rec: &Recording,
    mut read: impl FnMut(&gst::CapsRef, &gst::BufferRef) -> Option<(usize, usize)>,
    phases: &[Phase<'_>],
) {
    let frames = program(rec, |caps, b| {
        read(caps, b).expect("unreadable camera mark")
    });
    // No wrong camera, transient third size or reversion between phases or at Stop.
    let mut seen = frames
        .iter()
        .map(|(_, size, (id, _))| (*id, size.as_str()))
        .collect::<Vec<_>>();
    seen.dedup();
    let mut expected = phases
        .iter()
        .map(|(_, id, size, _, _)| (*id, *size))
        .collect::<Vec<_>>();
    expected.dedup();
    assert_eq!(seen, expected);
    let mut last = [None; 2];
    for (_, _, (camera, n)) in &frames {
        assert!(
            last[*camera].replace(*n).is_none_or(|old| old <= *n),
            "old camera picture"
        );
    }
    for (range, camera, size, fps, source_hz) in phases {
        let pts = timeline::times(&rec[range.clone()]).video;
        let errors = pts.iter().enumerate().map(|(i, &p)| {
            i64::try_from(p - pts[0]).unwrap() - i as i64 * (90000 / i64::from(*fps))
        });
        let high = errors.clone().max().unwrap();
        assert!(high - errors.min().unwrap() <= 1, "drifting {fps} fps");
        let mut marks = Vec::new();
        for (_, actual, (id, n)) in frames.iter().filter(|(p, ..)| range.contains(p)) {
            assert_eq!(actual.as_str(), *size);
            assert_eq!(id, camera);
            marks.push(*n);
        }
        assert_eq!(marks.len(), pts.len());
        let hz = usize::try_from(*fps).unwrap();
        assert!(marks.len() > hz);
        let min = *source_hz / hz;
        let max = source_hz.div_ceil(hz);
        for pair in marks.windows(2) {
            assert!(
                (min..=max).contains(&(pair[1] - pair[0])),
                "cadence {pair:?}"
            );
        }
        for second in marks.windows(hz + 1) {
            assert_eq!(second[hz] - second[0], *source_hz);
        }
    }
}
