//! The program encoder's own restart/fault counters, read off the live element.
//!
//! The Rockchip MPP encoder recovers from a runtime failure by destroying and
//! recreating its MPP context, bounded to three restarts per ten seconds
//! (`gstreamer-rockchip` `docs/ENCODER-RUNTIME-CONTRACT.md`). That recovery is
//! the *point* — a stream survives a fault instead of dying — but until this
//! module existed the engine never asked, so a real hardware fault on a shipped
//! board left no trace anywhere in the product: the counter advanced inside the
//! element and nothing read it.
//!
//! Two read-only `uint64` GObject properties carry it:
//!
//! | Property | Counts |
//! |---|---|
//! | `encoder-restarts` | EVERY successful bounded MPP context restart, whatever the cause — timeouts, other runtime MPP errors, and kernel-attributed hardware faults alike. Always live. |
//! | `kernel-faults` | only the kernel-attributed subset (`mpp_task_error`). Stays `0` unless the encoder's own `GST_MPP_FAULT_BRIDGE=1` is set, so a plain `0` means "not armed", never "healthy". |
//!
//! `encoder-restarts` is therefore the signal worth acting on, and `kernel-faults`
//! rides along because reading a second property costs nothing.
//!
//! Three rules shape everything below.
//!
//! **The properties are polled, never subscribed.** The plugin emits no
//! `g_object_notify` for either counter (verified against a live element: `-v`
//! reports nothing when the value changes), so a signal handler would be wired to
//! an edge that is never raised.
//!
//! **Only an INCREASE is news.** The absolute value starts at `0` and says nothing
//! on its own, so a reader that alerted on "non-zero" would be silent for the one
//! sample that matters and then shout forever afterwards. The comparison is always
//! against this element's own previous sample.
//!
//! **A property that is not there is not a failure.** A software encoder
//! (`x264enc`), a passthrough session (no encoder at all) and a Rockchip plugin
//! predating either counter are all ordinary configurations. Absence resolves to
//! "nothing to report" — an absent `encoder_restarts` on the wire, no log line —
//! and never to a fabricated zero, which would read as a positive claim of health
//! from an element that was never asked.

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use parking_lot::Mutex;

/// Every bounded MPP context restart the element has performed, any cause.
pub(crate) const ENCODER_RESTARTS_PROPERTY: &str = "encoder-restarts";
/// The kernel-attributed (`mpp_task_error`) subset of the above.
pub(crate) const KERNEL_FAULTS_PROPERTY: &str = "kernel-faults";

/// One reading of an encoder's counters. `kernel_faults` is `None` on a plugin
/// that does not carry that property — distinct from `Some(0)`, which means the
/// property exists and the fault bridge has attributed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct EncoderHealthSample {
    pub(crate) restarts: u64,
    pub(crate) kernel_faults: Option<u64>,
}

/// An observed INCREASE in [`ENCODER_RESTARTS_PROPERTY`] since the previous
/// sample. Only ever constructed for a real rise, so its existence IS the event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EncoderRestartDelta {
    pub(crate) previous_restarts: u64,
    pub(crate) restarts: u64,
    pub(crate) restarts_delta: u64,
    pub(crate) previous_kernel_faults: Option<u64>,
    pub(crate) kernel_faults: Option<u64>,
}

impl EncoderRestartDelta {
    /// The `kernel-faults` half of the operator-facing log line: its own before →
    /// after pair, or a stated `unavailable` when the plugin has no such property.
    /// Never rendered as `0`, which would read as a measurement rather than an
    /// absent instrument.
    pub(crate) fn kernel_faults_report(&self) -> String {
        match (self.previous_kernel_faults, self.kernel_faults) {
            (Some(previous), Some(now)) => {
                format!("{previous} -> {now} (+{})", now.saturating_sub(previous))
            }
            _ => "unavailable".to_string(),
        }
    }
}

/// A live encoder element's counter watch: what it exposes, and what it last read.
pub(crate) struct EncoderHealth {
    /// The encoder's FACTORY name (`mpph265enc`), not its graph instance name —
    /// a log line naming `venc_bps` tells an operator nothing about which
    /// element recovered.
    factory: String,
    last: Mutex<EncoderHealthSample>,
}

/// Read a readable `uint64` property, or `None` when the element does not expose
/// one under that name. The type check is not defensive noise: `property::<u64>`
/// PANICS on a name the element does not carry and on a type mismatch, and this
/// element comes from a separately versioned plugin package
/// (`gstreamer1.0-rockchip-ceralive`) whose property set is a runtime fact rather
/// than a compile-time one.
fn read_counter(element: &gst::Element, name: &str) -> Option<u64> {
    let spec = element.find_property(name)?;
    if spec.value_type() != u64::static_type() || !spec.flags().contains(glib::ParamFlags::READABLE)
    {
        return None;
    }
    Some(element.property::<u64>(name))
}

fn sample(element: &gst::Element) -> Option<EncoderHealthSample> {
    Some(EncoderHealthSample {
        restarts: read_counter(element, ENCODER_RESTARTS_PROPERTY)?,
        kernel_faults: read_counter(element, KERNEL_FAULTS_PROPERTY),
    })
}

impl EncoderHealth {
    /// Start watching `encoder`, or `None` when it exposes no
    /// [`ENCODER_RESTARTS_PROPERTY`].
    ///
    /// The baseline is taken HERE, at session build, against a freshly created
    /// element whose counters are `0`. Seeding on the first *tick* instead would
    /// swallow any restart that happened in the window between the graph reaching
    /// PLAYING and the first heartbeat — precisely the startup window in which a
    /// misconfigured encoder is most likely to fault.
    pub(crate) fn probe(encoder: &gst::Element) -> Option<Self> {
        let baseline = sample(encoder)?;
        Some(Self {
            factory: encoder
                .factory()
                .map_or_else(|| encoder.name().to_string(), |f| f.name().to_string()),
            last: Mutex::new(baseline),
        })
    }

    pub(crate) fn factory(&self) -> &str {
        &self.factory
    }

    /// The most recent sample, without touching the element. `active_encode` is
    /// built at several call sites and on paths that hold the engine mutex; the
    /// counters it reports are whatever the last [`Self::observe`] read.
    pub(crate) fn latest(&self) -> EncoderHealthSample {
        *self.last.lock()
    }

    /// Re-read the element and return the delta ONLY when `encoder-restarts` rose.
    ///
    /// A value that stayed put or went backwards (an element that replaced its
    /// counters under us) yields `None`: this reports restarts, not arithmetic.
    pub(crate) fn observe(&self, encoder: &gst::Element) -> Option<EncoderRestartDelta> {
        let now = sample(encoder)?;
        let mut last = self.last.lock();
        let previous = *last;
        *last = now;
        drop(last);
        if now.restarts <= previous.restarts {
            return None;
        }
        Some(EncoderRestartDelta {
            previous_restarts: previous.restarts,
            restarts: now.restarts,
            restarts_delta: now.restarts - previous.restarts,
            previous_kernel_faults: previous.kernel_faults,
            kernel_faults: now.kernel_faults,
        })
    }
}
