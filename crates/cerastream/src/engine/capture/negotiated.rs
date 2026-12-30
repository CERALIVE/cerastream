//! Exact input formats on the live graph, never the throwaway readiness probe.
use crate::engine::capture_rebind::bus_error::capture_leg_id_from_element_name;
use crate::engine::probe::{caps_mode, network_input_codec_token};
use gstreamer::{self as gst, prelude::*};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

fn format(caps: &gst::Caps) -> Option<String> {
    let (width, height, _) = caps_mode(caps)?;
    let s = caps.structure(0)?;
    let codec = if s.name() == "video/x-raw" {
        "raw".to_owned()
    } else {
        network_input_codec_token(caps)?
    };
    let rate = s.get::<gst::Fraction>("framerate").ok()?;
    Some(format!(
        "codec={codec} size={width}x{height} rate={}/{}",
        rate.numer(),
        rate.denom()
    ))
}

pub(super) fn observe(
    pipeline: &gst::Pipeline,
    source: &gst::Element,
    report: impl Fn(String) + Send + Sync + 'static,
) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let name = source.name();
    let Some(node) = capture_leg_id_from_element_name(&name) else {
        return;
    };
    // Only the public video node, never a device label, serial or full caps.
    let Some(number) = node.strip_prefix("/dev/video") else {
        return;
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return;
    }
    let Some(pad) = source.static_pad("src") else {
        return;
    };
    let graph = pipeline.name();
    let open = NEXT.fetch_add(1, Ordering::Relaxed);
    let prefix = format!("negotiated-format graph={graph} open={open} node={node}");
    let last = Mutex::new(None);
    pad.connect_notify(Some("caps"), move |pad, _| {
        let current = pad.current_caps().as_ref().and_then(format);
        let mut previous = last.lock();
        if *previous != current {
            if let Some(mode) = &current {
                report(format!("{prefix} {mode}"));
            }
            *previous = current;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn both_inputs_report_exact_changes_without_serials_or_duplicate_modes() {
        gst::init().unwrap();
        let pipeline = crate::engine::launch_watch::pipeline();
        let (tx, rx) = mpsc::channel();
        let camera = |id: &str| {
            // Activating an unlinked fakesrc starts a producer that can post EOS
            // before the fixture stores its caps. This pad has no producer.
            let source = gst::ElementFactory::make("identity")
                .name(format!("capleg:{id}:0"))
                .build()
                .unwrap();
            let send = tx.clone();
            observe(&pipeline, &source, move |line| send.send(line).unwrap());
            source
        };
        let pocket = camera("/dev/video8");
        let sony = camera("/dev/video7");
        let other = camera("/dev/video7-secret");
        let set = |source: &gst::Element,
                   media: &str,
                   width: i32,
                   height: i32,
                   rate: gst::Fraction,
                   tag: i32| {
            let caps = gst::Caps::builder(media)
                .field("width", width)
                .field("height", height)
                .field("framerate", rate)
                .field("serial", tag)
                .build();
            let pad = source.static_pad("src").unwrap();
            pad.set_active(true).unwrap();
            pad.store_sticky_event(&gst::event::Caps::new(&caps))
                .unwrap();
        };
        let ntsc = gst::Fraction::new(60000, 1001);
        set(
            &pocket,
            "video/x-h264",
            1280,
            720,
            gst::Fraction::new(30, 1),
            1,
        );
        set(&other, "image/jpeg", 1920, 1080, ntsc, 2);
        for tag in [3, 4] {
            set(&sony, "image/jpeg", 1920, 1080, ntsc, tag);
        }
        set(
            &sony,
            "image/jpeg",
            1920,
            1080,
            gst::Fraction::new(60, 1),
            5,
        );
        let lines: Vec<_> = rx.try_iter().collect();
        assert_eq!(lines.len(), 3);
        let prefix = format!("negotiated-format graph={} open=", pipeline.name());
        let parse = |i: usize| {
            lines[i]
                .strip_prefix(&prefix)
                .unwrap()
                .split_once(' ')
                .unwrap()
        };
        let (a, first) = parse(0);
        let (b, second) = parse(1);
        assert_ne!(a, b);
        assert_eq!(first, "node=/dev/video8 codec=h264 size=1280x720 rate=30/1");
        assert_eq!(
            second,
            "node=/dev/video7 codec=mjpeg size=1920x1080 rate=60000/1001"
        );
        assert_eq!(
            parse(2),
            (b, "node=/dev/video7 codec=mjpeg size=1920x1080 rate=60/1")
        );
    }
}
