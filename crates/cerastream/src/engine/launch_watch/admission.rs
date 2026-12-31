use super::*;
use gst::buffer::BufferMetaForeachAction::{Keep, Remove};
use gst::ReferenceTimestampMeta;
use std::ops::ControlFlow::Continue;

const MARKER: &str = "timestamp/x-cerastream-open";
const DATA: gst::PadProbeType = gst::PadProbeType::BUFFER.union(gst::PadProbeType::BUFFER_LIST);

fn each(
    info: &mut gst::PadProbeInfo<'_>,
    mut visit: impl FnMut(&mut gst::BufferRef) -> bool,
) -> bool {
    match info.data.as_mut() {
        Some(gst::PadProbeData::Buffer(b)) => visit(b.make_mut()),
        Some(gst::PadProbeData::BufferList(list)) => {
            let list = list.make_mut();
            (0..list.len()).all(|n| list.get_mut(n).is_some_and(&mut visit))
        }
        _ => false,
    }
}

impl Watch {
    pub(super) fn stamp(self: &Arc<Self>, pad: &gst::Pad, open: Open) -> Result<(), EngineError> {
        let graph = Arc::clone(self);
        let marker = gst::Caps::builder(MARKER)
            .field("attachment", open.0)
            .build();
        pad.add_probe(DATA, move |_, info| {
            if !graph.tagging.load(Ordering::Acquire) {
                return gst::PadProbeReturn::Remove;
            }
            if each(info, |buffer| {
                ReferenceTimestampMeta::add(
                    buffer,
                    &marker,
                    gst::ClockTime::from_nseconds(open.0),
                    None,
                );
                true
            }) {
                gst::PadProbeReturn::Ok
            } else {
                gst::PadProbeReturn::Drop
            }
        })
        .ok_or_else(|| invalid("cannot tag switch input"))?;
        Ok(())
    }
}

fn marked(buffer: &gst::BufferRef) -> bool {
    buffer.iter_meta::<ReferenceTimestampMeta>().any(|m| {
        m.reference()
            .structure(0)
            .is_some_and(|s| s.name() == MARKER)
    })
}

fn take_stamp(buffer: &mut gst::BufferRef) -> Option<Open> {
    let mut found = None;
    let mut valid = true;
    buffer.foreach_meta_mut(|mut m| {
        if let Some(meta) = m.downcast_ref::<ReferenceTimestampMeta>() {
            if let Some(s) = meta.reference().structure(0).filter(|s| s.name() == MARKER) {
                let id = s.get::<u64>("attachment").ok();
                valid &= found.is_none() && id == Some(meta.timestamp().nseconds());
                found = id.map(Open);
                return Continue(Remove);
            }
        }
        Continue(Keep)
    });
    found.filter(|_| valid)
}

impl Picture {
    pub(in crate::engine) fn guard(&self, switch: &gst::Element) -> Result<(), EngineError> {
        let graph = self.graph.clone();
        let src = switch
            .static_pad("src")
            .ok_or_else(|| invalid("no switch output"))?;
        // A returning camera can have a frame queued for a time already
        // covered by black. Reject stale raw frames before proof and encode,
        // never retimestamp a cut or drop compressed reference pictures.
        let last = Mutex::new(None);
        src.add_probe(DATA, move |pad, info| {
            let position = super::super::build::buffer_time(pad, info);
            let mut previous = last.lock();
            if let (Some(old), Some(new)) = (*previous, position) {
                if new <= old {
                    return gst::PadProbeReturn::Drop;
                }
            }
            // The open travels with the buffer, not the active-pad property. A push
            // already in flight at a cut has to meet the new grant here.
            if !graph.tagging.load(Ordering::Acquire)
                && !info.buffer().is_some_and(|b| marked(b))
                && !info.buffer_list().is_some_and(|l| l.iter().any(marked))
            {
                *previous = position.or(*previous);
                return gst::PadProbeReturn::Ok;
            }
            let mut open = None;
            let mut count = 0u64;
            let mut repeats = false;
            let valid = each(info, |b| {
                let stamp = take_stamp(b);
                if stamp.is_none() || (open.is_some() && open != stamp) {
                    return false;
                }
                open = stamp;
                count += 1;
                repeats |= b.flags().contains(gst::BufferFlags::GAP);
                b.size() != 0
                    && !b
                        .flags()
                        .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY)
            });
            let mut s = graph.state.lock();
            if !valid || s.selected != open || open.is_none_or(|o| s.failed(o)) || s.retired {
                return gst::PadProbeReturn::Drop;
            }
            if repeats {
                // The rate converter fills the steps between two pictures of a slower camera. They go out
                // with it, but only its own pictures prove that it sends.
                if s.crossing.is_none() {
                    return gst::PadProbeReturn::Drop;
                }
                *previous = position.or(*previous);
                return gst::PadProbeReturn::Ok;
            }
            let Some(next) = s.raw.checked_add(count) else {
                s.ended = true;
                return gst::PadProbeReturn::Drop;
            };
            *previous = position.or(*previous);
            s.raw = next;
            if s.crossing.is_none() {
                s.log_picture("selector_crossing");
            }
            s.crossing = Some(Instant::now());
            gst::PadProbeReturn::Ok
        })
        .ok_or_else(|| invalid("cannot guard switch output"))?;
        Ok(())
    }
}
