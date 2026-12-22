use gst::prelude::*;
use gstreamer as gst;

pub(super) struct Contract {
    pub switch: gst::Element,
    pub encoder: gst::Element,
    pub sink: gst::Pad,
    pub caps: gst::Caps,
    pub allocator_type: Option<gst::glib::Type>,
    pub edges: Vec<(gst::Pad, gst::Pad)>,
    pub tee: Option<(gst::Element, Vec<gst::Pad>)>,
    pub filters: Vec<(gst::Element, gst::Caps)>,
}

fn factory(element: &gst::Element) -> String {
    element
        .factory()
        .map(|f| f.name().to_string())
        .unwrap_or_default()
}

fn next(
    element: &gst::Element,
    edges: &mut Vec<(gst::Pad, gst::Pad)>,
) -> Result<gst::Element, gst::glib::BoolError> {
    let source = element
        .static_pad("src")
        .ok_or_else(|| gst::glib::bool_error!("allocation route: missing src pad"))?;
    peer(&source, edges)
}

fn peer(
    source: &gst::Pad,
    edges: &mut Vec<(gst::Pad, gst::Pad)>,
) -> Result<gst::Element, gst::glib::BoolError> {
    let sink = source
        .peer()
        .ok_or_else(|| gst::glib::bool_error!("allocation route: unlinked output"))?;
    let element = sink
        .parent_element()
        .ok_or_else(|| gst::glib::bool_error!("allocation route: orphan sink"))?;
    if element.sink_pads().len() != 1 {
        return Err(gst::glib::bool_error!(
            "allocation route: unexpected consumer inputs"
        ));
    }
    edges.push((source.clone(), sink));
    Ok(element)
}

impl Contract {
    pub fn inspect(
        pipeline: &gst::Pipeline,
        encoder: &gst::Element,
        caps: &gst::Caps,
        preview: (u32, u32),
    ) -> Result<Self, gst::glib::BoolError> {
        if !matches!(factory(encoder).as_str(), "mpph264enc" | "mpph265enc") {
            return Err(gst::glib::bool_error!(
                "allocation route: not a program MPP encoder"
            ));
        }
        let switch = pipeline
            .by_name("video_switch")
            .ok_or_else(|| gst::glib::bool_error!("allocation route: no video switch"))?;
        if factory(&switch) != "fallbackswitch" {
            return Err(gst::glib::bool_error!(
                "allocation route: unexpected switch"
            ));
        }
        let mut edges = Vec::new();
        let mut filters = Vec::new();
        let queue = next(&switch, &mut edges)?;
        if factory(&queue) != "queue" {
            return Err(gst::glib::bool_error!(
                "allocation route: expected program queue"
            ));
        }
        let downstream = next(&queue, &mut edges)?;
        let tee = if downstream == *encoder {
            None
        } else {
            if factory(&downstream) != "tee" {
                return Err(gst::glib::bool_error!(
                    "allocation route: intervening program transform"
                ));
            }
            let outputs = downstream.src_pads();
            if outputs.is_empty() || outputs.len() > 2 {
                return Err(gst::glib::bool_error!(
                    "allocation route: unexpected tee consumers"
                ));
            }
            let mut program_found = false;
            for output in &outputs {
                let consumer = peer(output, &mut edges)?;
                if consumer == *encoder {
                    program_found = true;
                } else {
                    inspect_preview(consumer, preview, &mut edges, &mut filters)?;
                }
            }
            if !program_found {
                return Err(gst::glib::bool_error!(
                    "allocation route: program encoder is not a direct tee consumer"
                ));
            }
            Some((downstream, outputs))
        };
        let sink = encoder
            .static_pad("sink")
            .ok_or_else(|| gst::glib::bool_error!("allocation route: encoder has no sink"))?;
        Ok(Self {
            switch,
            encoder: encoder.clone(),
            sink,
            caps: caps.clone(),
            allocator_type: None,
            edges,
            tee,
            filters,
        })
    }

    pub fn intact(&self) -> bool {
        self.filters.iter().all(|(filter, caps)| {
            filter.property::<Option<gst::Caps>>("caps").as_ref() == Some(caps)
        }) && self
            .edges
            .iter()
            .all(|(source, sink)| source.peer().as_ref() == Some(sink))
            && self.tee.as_ref().is_none_or(|(tee, outputs)| {
                let current = tee.src_pads();
                current.len() == outputs.len() && current.iter().all(|pad| outputs.contains(pad))
            })
    }
}

fn inspect_preview(
    mut element: gst::Element,
    (width, height): (u32, u32),
    edges: &mut Vec<(gst::Pad, gst::Pad)>,
    filters: &mut Vec<(gst::Element, gst::Caps)>,
) -> Result<(), gst::glib::BoolError> {
    for expected in [
        "valve",
        "queue",
        "rgaconvert",
        "capsfilter",
        "mpph264enc",
        "h264parse",
        "capsfilter",
        "appsink",
    ] {
        if factory(&element) != expected {
            return Err(gst::glib::bool_error!(
                "allocation route: unsupported preview topology at {expected}"
            ));
        }
        if expected == "capsfilter" {
            let caps = element
                .property::<Option<gst::Caps>>("caps")
                .ok_or_else(|| gst::glib::bool_error!("allocation route: missing preview caps"))?;
            let allowed: gst::Caps = if edges.len() >= 2
                && edges[edges.len() - 1]
                    .0
                    .parent_element()
                    .is_some_and(|e| factory(&e) == "rgaconvert")
            {
                format!("video/x-raw,format=NV12,width={width},height={height}")
            } else {
                "video/x-h264,stream-format=byte-stream,alignment=au".to_string()
            }
            .parse()
            .map_err(|_| gst::glib::bool_error!("allocation route: invalid preview contract"))?;
            if !caps.is_subset(&allowed) {
                return Err(gst::glib::bool_error!(
                    "allocation route: incompatible preview caps"
                ));
            }
            filters.push((element.clone(), caps));
        }
        if expected != "appsink" {
            if element.src_pads().len() != 1 {
                return Err(gst::glib::bool_error!(
                    "allocation route: branching preview transform"
                ));
            }
            element = next(&element, edges)?;
        }
    }
    Ok(())
}
