//! Capture-source discovery and source-leg construction.
//!
//! Two concerns live here:
//!
//!   * **Source builders** ([`spec`]) — one [`SourceSpec`] per ingest
//!     [`InputKind`] (v4l2 HDMI/camlink/MJPEG, UVC-H.264, RTMP/SRT ingest, test
//!     pattern, ALSA audio), expressed in Task 19's graph types and spliceable
//!     into a [`GraphSpec`](crate::graph::spec::GraphSpec).
//!   * **Hotplug discovery** ([`registry`], [`monitor`]) — a
//!     [`DeviceRegistry`] driven by a `GstDeviceMonitor` ([`monitor`], the `gst`
//!     feature). Discovered `GstDevice`s are normalized to [`DiscoveredDevice`],
//!     de-duplicated and debounced, and surfaced as [`DeviceEvent`]s through an
//!     [`EventSink`].
//!
//! No switching policy lives here — selection is recorded only so a yanked
//! active device raises [`DeviceEvent::SourceLost`]; Task 25 owns switching.

mod alsa_hotplug;
pub mod alsa_pcm;
pub mod deliverable;
pub mod device;
pub mod dv_timings;
pub mod event;
pub mod mode_barrier;
pub mod mode_ladders;
pub mod naming;
pub mod node_loss;
pub mod physical_group;
pub mod pw_identity;
#[cfg(feature = "gst")]
pub mod pw_registry;
pub mod reconnect;
pub mod registry;
pub mod spec;
pub mod usb_attachment;
pub mod uvc_selector;

#[cfg(feature = "gst")]
pub mod monitor;
#[cfg(feature = "gst")]
mod props;

pub use alsa_hotplug::kernel_alsa_card_id;
pub use alsa_pcm::AlsaPcmSpec;
pub use deliverable::{is_uvc_compressed, parse_usb_id, refine_deliverable, DeliverableModes};
#[cfg(feature = "gst")]
pub use deliverable::{probe_deliverable_modes, DELIVERABLE_FILTER_SIGNAL, UVC_SOURCE_FACTORY};
pub use device::{CapsEntry, CapsSummary, DeviceKind, DiscoveredDevice, PlatformHints};
pub use dv_timings::{
    any_degenerate, mode_from_bt, probe_dv_timings, refine_entries, BtTimings, DvMode, DvProbe,
};
pub use event::{DeviceEvent, EventSink, NullSink};
pub use mode_barrier::{
    await_v4l2_node, classify_barrier, find_by_identity, BarrierOutcome,
    DEFAULT_MODE_BARRIER_BOUND, REASON_MODE_BARRIER_IDENTITY, REASON_MODE_BARRIER_TIMEOUT,
};
pub use mode_ladders::carry_mode_ladders;
pub use naming::{
    device_transport, product_name, resolve_identities, stable_identity, uvc_device_selector,
    DeviceIdentity, Transport,
};
pub use node_loss::{
    classify_reenumeration, recover, scan_usb_video, NodeLossOutcome, NodeLossWatch, UsbIdentity,
    UsbVideoDevice, DEFAULT_OBSERVATION_WINDOW, DEFAULT_REENUMERATION_BOUND,
};
pub use physical_group::{
    carry_physical_identity, physical_group_id, physical_identity, same_physical_group,
    PhysicalIdentity,
};
pub use pw_identity::{resolve_target as resolve_pipewire_target, PipeWireNodeIdentity};
pub use reconnect::{
    drive_source_reconnect, Clock, RealClock, SourceReconnectOutcome, SourceStartAttempt,
    SrtIngestReconnect, SRT_INGEST_RECONNECT_BASE_MS, SRT_INGEST_RECONNECT_MAX_ATTEMPTS,
    SRT_INGEST_RECONNECT_MAX_MS,
};
pub use registry::{DeviceRegistry, DEFAULT_DEBOUNCE};
pub use spec::{
    srt_ingest_uri, InputKind, SourceSpec, SpliceTaps, Tap, SRT_INGEST_DEFAULT_PORT,
    SRT_INGEST_STREAMID,
};
pub use uvc_selector::{
    attachment_stands, is_plausible_serial, resolve_uvc_selector, still_plugged_in,
};

#[cfg(feature = "gst")]
pub use monitor::{
    summarize_caps, DeviceMonitor, MonitorConfig, AUDIO_CARD_EXCLUDES, INITIAL_ENUMERATION_BOUND,
};
