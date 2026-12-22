use std::sync::{Arc, Weak};

use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

mod contract;
mod proposal;

#[cfg(test)]
mod tests;

use contract::Contract;

struct Route {
    contract: Contract,
    accepting: Mutex<bool>,
    probes: Mutex<Vec<(gst::glib::WeakRef<gst::Pad>, gst::PadProbeId)>>,
}

pub(crate) struct AllocationRouter {
    route: Arc<Route>,
    added: Option<gst::glib::SignalHandlerId>,
    removed: Option<gst::glib::SignalHandlerId>,
}

impl AllocationRouter {
    /// `preview` is the size the session spliced its preview branch at. It cannot
    /// be read back from `caps`: without a picture shape a 4:3 program still
    /// previews at 640x360.
    pub(crate) fn install(
        pipeline: &gst::Pipeline,
        encoder: &gst::Element,
        caps: &gst::Caps,
        preview: (u32, u32),
    ) -> Result<Self, gst::glib::BoolError> {
        Self::attach(Contract::inspect(pipeline, encoder, caps, preview)?)
    }

    fn attach(contract: Contract) -> Result<Self, gst::glib::BoolError> {
        let route = Arc::new(Route {
            contract,
            accepting: Mutex::new(true),
            probes: Mutex::new(Vec::new()),
        });
        let weak = Arc::downgrade(&route);
        let added = route.contract.switch.connect_pad_added(move |_, pad| {
            if let Some(route) = weak.upgrade() {
                route.attach_pad(pad);
            }
        });
        let weak = Arc::downgrade(&route);
        let removed = route.contract.switch.connect_pad_removed(move |_, pad| {
            if let Some(route) = weak.upgrade() {
                route.remove_pad(pad);
            }
        });
        for pad in route.contract.switch.sink_pads() {
            route.attach_pad(&pad);
        }
        Ok(Self {
            route,
            added: Some(added),
            removed: Some(removed),
        })
    }

    pub(crate) fn close(&self) {
        // Held across the direct query: acquiring it drains callbacks before encoder teardown.
        *self.route.accepting.lock() = false;
    }
}

impl Route {
    fn attach_pad(self: &Arc<Self>, pad: &gst::Pad) {
        if pad.direction() != gst::PadDirection::Sink {
            return;
        }
        let mut probes = self.probes.lock();
        if probes
            .iter()
            .any(|(existing, _)| existing.upgrade().as_ref() == Some(pad))
        {
            return;
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        if let Some(id) = pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
            if !info.mask.contains(gst::PadProbeType::PUSH) {
                return gst::PadProbeReturn::Ok;
            }
            let Some(query) = info.query_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            let gst::QueryViewMut::Allocation(allocation) = query.view_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            match weak.upgrade() {
                Some(route) if route.forward(allocation) => gst::PadProbeReturn::Handled,
                _ => gst::PadProbeReturn::Drop,
            }
        }) {
            probes.push((pad.downgrade(), id));
        }
    }

    fn remove_pad(&self, pad: &gst::Pad) {
        let mut probes = self.probes.lock();
        if let Some(index) = probes
            .iter()
            .position(|(existing, _)| existing.upgrade().as_ref() == Some(pad))
        {
            let (_, id) = probes.swap_remove(index);
            pad.remove_probe(id);
        }
    }

    fn forward(&self, allocation: &mut gst::query::Allocation) -> bool {
        let accepting = self.accepting.lock();
        if !*accepting
            || !matches!(
                self.contract.encoder.current_state(),
                gst::State::Paused | gst::State::Playing
            )
            || !self.contract.intact()
        {
            return false;
        }
        let Some(caps) = allocation.caps() else {
            return false;
        };
        if !proposal::compatible_request(caps, &self.contract) {
            return false;
        }
        let caps = caps.to_owned();
        let mut fresh = gst::query::Allocation::new(Some(&caps), allocation.need_pool());
        if !self.contract.sink.query(&mut fresh)
            || fresh.caps() != Some(caps.as_ref())
            || !proposal::valid(&fresh, &self.contract)
        {
            return false;
        }
        let Some(structure) = fresh.structure() else {
            return false;
        };
        let target = allocation.structure_mut();
        target.remove_all_fields();
        for (name, value) in structure.iter() {
            target.set_value(name, value.to_owned());
        }
        true
    }
}

impl Drop for AllocationRouter {
    fn drop(&mut self) {
        self.close();
        if let Some(id) = self.added.take() {
            self.route.contract.switch.disconnect(id);
        }
        if let Some(id) = self.removed.take() {
            self.route.contract.switch.disconnect(id);
        }
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        for (pad, id) in self.probes.get_mut().drain(..) {
            if let Some(pad) = pad.upgrade() {
                pad.remove_probe(id);
            }
        }
    }
}
