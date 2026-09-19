//! Test-only lifetime tracer. Addresses are identities, never dereferenced after free.

use std::collections::HashMap;
use std::ptr::NonNull;

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

#[path = "ownership_check.rs"]
mod criterion;
pub use criterion::{check, Counts};

pub const CLASSES: [&str; 3] = ["pipeline", "pool", "allocator"];

#[derive(Default)]
struct State {
    counts: [Counts; 3],
    live: HashMap<usize, usize>,
    reused_live_address: bool,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct OwnershipTracer {
        pub(super) state: Mutex<State>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for OwnershipTracer {
        const NAME: &'static str = "CerastreamTestOwnershipTracer";
        type Type = super::OwnershipTracer;
        type ParentType = gst::Tracer;
    }

    impl ObjectImpl for OwnershipTracer {
        fn constructed(&self) {
            self.parent_constructed();
            self.register_hook(TracerHook::ObjectCreated);
            self.register_hook(TracerHook::ObjectDestroyed);
        }
    }

    impl GstObjectImpl for OwnershipTracer {}

    impl TracerImpl for OwnershipTracer {
        fn object_created(&self, _ts: u64, object: &gst::Object) {
            let kind = if object.is::<gst::Pipeline>() {
                0
            } else if object.is::<gst::BufferPool>() {
                1
            } else if object.is::<gst::Allocator>() {
                2
            } else {
                return;
            };
            let mut state = self.state.lock();
            if state.live.insert(object.as_ptr().addr(), kind).is_some() {
                state.reused_live_address = true;
            }
            state.counts[kind].created += 1;
        }

        fn object_destroyed(&self, _ts: u64, object: NonNull<gst::ffi::GstObject>) {
            let mut state = self.state.lock();
            if let Some(kind) = state.live.remove(&object.as_ptr().addr()) {
                state.counts[kind].freed += 1;
            }
        }
    }
}

glib::wrapper! {
    pub struct OwnershipTracer(ObjectSubclass<imp::OwnershipTracer>)
        @extends gst::Tracer, gst::Object;
}

impl OwnershipTracer {
    pub fn start() -> Self {
        glib::Object::new()
    }

    pub fn snapshot(&self) -> [Counts; 3] {
        let state = self.imp().state.lock();
        assert!(
            !state.reused_live_address,
            "creation/destruction trace lost an event"
        );
        state.counts
    }
}

#[test]
#[ignore = "process-global tracer: isolated by the memory-cycle CI runner"]
fn allocator_retention_control() {
    // Given fresh DMA-BUF allocator objects; constructing them opens no device or FD.
    gst::init().expect("GStreamer");
    let tracer = OwnershipTracer::start();
    let mut held = Vec::new();
    for count in 1..=3 {
        let allocator = gstreamer_allocators::DmaBufAllocator::new();
        held.push(allocator);
        // When ownership is deliberately retained; then the same criterion rejects it.
        assert_eq!(
            check(Counts::default(), tracer.snapshot()[2]),
            Err(criterion::Failure::Retained(count))
        );
    }
    drop(held);
    assert_eq!(
        tracer.snapshot()[2],
        Counts {
            created: 3,
            freed: 3
        }
    );
    assert_eq!(check(Counts::default(), tracer.snapshot()[2]), Ok(()));
    println!("ALLOCATOR-CONTROL retained=1,2,3 created=3 freed=3");
}
