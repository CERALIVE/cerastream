//! Encoder restart/fault observability (`engine::encoder_health`).
//!
//! **There is no RK3588 in this environment** — no `/dev/mpp_service`, no
//! `gstreamer1.0-rockchip-ceralive` — so the real `mpph265enc` cannot be
//! instantiated here. The seam these tests drive is therefore a pair of REAL
//! `GstElement` subclasses registered at test time, one carrying both
//! `uint64` read-only counters and one carrying only `encoder-restarts` (the
//! pre-PR-#44 plugin shape). That is deliberately not a Rust fake of the
//! *module*: the property lookup, the `G_TYPE_UINT64` check, the readable-flag
//! check and `property::<u64>` all execute against real GObject machinery, so
//! everything this module could get wrong about reading a property is exercised.
//!
//! What it cannot establish is that the Rockchip plugin's own counter advances on
//! a real silicon fault — that is the plugin's contract, already proven on a Rock
//! 5B+ by fault injection, and it is not re-litigated here.

use std::sync::atomic::{AtomicU64, Ordering};

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;

use super::encoder_health::{EncoderHealth, ENCODER_RESTARTS_PROPERTY, KERNEL_FAULTS_PROPERTY};

mod imp {
    use super::{AtomicU64, Ordering};
    use gstreamer as gst;
    use gstreamer::glib;
    use gstreamer::glib::prelude::*;
    use gstreamer::subclass::prelude::*;

    /// Exposes both counters, exactly as `gstmppenc.c` installs them:
    /// `g_param_spec_uint64(..., G_PARAM_READABLE | G_PARAM_STATIC_STRINGS)`.
    #[derive(Default)]
    pub struct FaultingEncoder {
        pub restarts: AtomicU64,
        pub kernel_faults: AtomicU64,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FaultingEncoder {
        const NAME: &'static str = "CerastreamTestFaultingEncoder";
        type Type = super::FaultingEncoder;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for FaultingEncoder {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> = std::sync::OnceLock::new();
            PROPS.get_or_init(|| {
                vec![
                    glib::ParamSpecUInt64::builder("encoder-restarts")
                        .read_only()
                        .build(),
                    glib::ParamSpecUInt64::builder("kernel-faults")
                        .read_only()
                        .build(),
                ]
            })
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "encoder-restarts" => self.restarts.load(Ordering::Relaxed).to_value(),
                "kernel-faults" => self.kernel_faults.load(Ordering::Relaxed).to_value(),
                other => panic!("unexpected property read: {other}"),
            }
        }
    }

    impl GstObjectImpl for FaultingEncoder {}
    impl ElementImpl for FaultingEncoder {}

    /// The plugin shape that predates PR #44: `encoder-restarts` and nothing else.
    #[derive(Default)]
    pub struct LegacyEncoder {
        pub restarts: AtomicU64,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LegacyEncoder {
        const NAME: &'static str = "CerastreamTestLegacyEncoder";
        type Type = super::LegacyEncoder;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for LegacyEncoder {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> = std::sync::OnceLock::new();
            PROPS.get_or_init(|| {
                vec![glib::ParamSpecUInt64::builder("encoder-restarts")
                    .read_only()
                    .build()]
            })
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "encoder-restarts" => self.restarts.load(Ordering::Relaxed).to_value(),
                other => panic!("unexpected property read: {other}"),
            }
        }
    }

    impl GstObjectImpl for LegacyEncoder {}
    impl ElementImpl for LegacyEncoder {}

    /// A counter under a name we read but with the WRONG GObject type. Reading it
    /// as `u64` would abort the process, which is why `read_counter` type-checks.
    #[derive(Default)]
    pub struct MistypedEncoder;

    #[glib::object_subclass]
    impl ObjectSubclass for MistypedEncoder {
        const NAME: &'static str = "CerastreamTestMistypedEncoder";
        type Type = super::MistypedEncoder;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for MistypedEncoder {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> = std::sync::OnceLock::new();
            PROPS.get_or_init(|| {
                vec![glib::ParamSpecString::builder("encoder-restarts")
                    .read_only()
                    .build()]
            })
        }

        fn property(&self, _id: usize, _pspec: &glib::ParamSpec) -> glib::Value {
            "not-a-counter".to_value()
        }
    }

    impl GstObjectImpl for MistypedEncoder {}
    impl ElementImpl for MistypedEncoder {}
}

glib::wrapper! {
    pub struct FaultingEncoder(ObjectSubclass<imp::FaultingEncoder>)
        @extends gst::Element, gst::Object;
}

glib::wrapper! {
    pub struct LegacyEncoder(ObjectSubclass<imp::LegacyEncoder>)
        @extends gst::Element, gst::Object;
}

glib::wrapper! {
    pub struct MistypedEncoder(ObjectSubclass<imp::MistypedEncoder>)
        @extends gst::Element, gst::Object;
}

impl FaultingEncoder {
    fn new() -> Self {
        glib::Object::new()
    }

    /// Drive the counters the way the plugin does: `restarts` only ever rises on
    /// a *successful* context recreation, `kernel_faults` on each attributed task
    /// error (so it can climb several times per restart).
    fn set_counters(&self, restarts: u64, kernel_faults: u64) {
        use gstreamer::subclass::prelude::ObjectSubclassIsExt;
        self.imp().restarts.store(restarts, Ordering::Relaxed);
        self.imp()
            .kernel_faults
            .store(kernel_faults, Ordering::Relaxed);
    }
}

impl LegacyEncoder {
    fn new() -> Self {
        glib::Object::new()
    }

    fn set_restarts(&self, restarts: u64) {
        use gstreamer::subclass::prelude::ObjectSubclassIsExt;
        self.imp().restarts.store(restarts, Ordering::Relaxed);
    }
}

impl MistypedEncoder {
    fn new() -> Self {
        glib::Object::new()
    }
}

fn init() -> bool {
    gst::init().is_ok()
}

#[test]
fn a_counter_bearing_encoder_is_watched_and_reports_its_factory_or_name() {
    let obj = FaultingEncoder::new();
    let element: gst::Element = obj.upcast();
    let health = EncoderHealth::probe(&element).expect("both counters are exposed");

    // A subclass registered at test time has no ElementFactory, so the watch
    // falls back to the element's own name rather than reporting nothing.
    assert!(
        !health.factory().is_empty(),
        "the log line always has something to name"
    );
    let baseline = health.latest();
    assert_eq!(baseline.restarts, 0);
    assert_eq!(
        baseline.kernel_faults,
        Some(0),
        "an EXPOSED kernel-faults counter reads Some(0), never None"
    );
}

#[test]
fn only_an_increase_in_encoder_restarts_is_reported() {
    let obj = FaultingEncoder::new();
    let element: gst::Element = obj.clone().upcast();
    let health = EncoderHealth::probe(&element).expect("counters exposed");

    assert!(
        health.observe(&element).is_none(),
        "a quiet encoder reports nothing, however many times it is polled"
    );
    assert!(health.observe(&element).is_none());

    // The 2026-09-19 Rock drill's own shape: three attributed faults, then the
    // restart that recovered from them.
    obj.set_counters(1, 3);
    let delta = health
        .observe(&element)
        .expect("a restart rose, so it is reported");
    assert_eq!(delta.previous_restarts, 0);
    assert_eq!(delta.restarts, 1);
    assert_eq!(delta.restarts_delta, 1);
    assert_eq!(delta.kernel_faults, Some(3));
    assert_eq!(delta.kernel_faults_report(), "0 -> 3 (+3)");

    assert!(
        health.observe(&element).is_none(),
        "the SAME restart is news exactly once"
    );
    assert_eq!(health.latest().restarts, 1);
}

#[test]
fn a_restart_burst_reports_its_exact_count_and_delta() {
    let obj = FaultingEncoder::new();
    let element: gst::Element = obj.clone().upcast();
    let health = EncoderHealth::probe(&element).expect("counters exposed");

    obj.set_counters(1, 1);
    assert_eq!(health.observe(&element).map(|d| d.restarts_delta), Some(1));

    // Two more restarts inside one 2 s heartbeat window: the operator is told the
    // absolute count AND how many arrived, never just "it restarted".
    obj.set_counters(3, 9);
    let delta = health.observe(&element).expect("restarts rose again");
    assert_eq!(delta.previous_restarts, 1);
    assert_eq!(delta.restarts, 3);
    assert_eq!(delta.restarts_delta, 2);
    assert_eq!(delta.kernel_faults_report(), "1 -> 9 (+8)");
}

#[test]
fn a_counter_that_goes_backwards_is_not_a_restart() {
    let obj = FaultingEncoder::new();
    let element: gst::Element = obj.clone().upcast();
    let health = EncoderHealth::probe(&element).expect("counters exposed");

    obj.set_counters(5, 5);
    assert!(health.observe(&element).is_some());
    obj.set_counters(2, 2);
    assert!(
        health.observe(&element).is_none(),
        "a counter that regressed is not evidence of a restart"
    );
    assert_eq!(
        health.latest().restarts,
        2,
        "the baseline still tracks the element, so the next real rise is a +1"
    );
    obj.set_counters(3, 2);
    assert_eq!(health.observe(&element).map(|d| d.restarts_delta), Some(1));
}

#[test]
fn a_plugin_without_kernel_faults_still_reports_restarts() {
    let obj = LegacyEncoder::new();
    let element: gst::Element = obj.clone().upcast();
    let health = EncoderHealth::probe(&element).expect("encoder-restarts alone is enough");

    assert_eq!(health.latest().kernel_faults, None);
    obj.set_restarts(2);
    let delta = health.observe(&element).expect("restarts rose");
    assert_eq!(delta.restarts_delta, 2);
    assert_eq!(delta.kernel_faults, None);
    assert_eq!(
        delta.kernel_faults_report(),
        "unavailable",
        "an absent instrument is STATED, never rendered as a measured zero"
    );
}

#[test]
fn an_encoder_with_no_counters_is_not_watched() {
    if !init() {
        eprintln!("SKIP an_encoder_with_no_counters_is_not_watched: gstreamer init failed");
        return;
    }
    let Ok(software) = gst::ElementFactory::make("identity").build() else {
        eprintln!("SKIP an_encoder_with_no_counters_is_not_watched: no identity element");
        return;
    };
    assert!(
        EncoderHealth::probe(&software).is_none(),
        "a software encoder exposes no restart counter; absence is not a fault"
    );
}

#[test]
fn a_counter_of_the_wrong_type_is_refused_instead_of_aborting() {
    // `property::<u64>` on a string property aborts the process, so the type
    // check is what keeps a mismatched plugin package from killing the engine.
    let obj = MistypedEncoder::new();
    let element: gst::Element = obj.upcast();
    assert!(element.find_property(ENCODER_RESTARTS_PROPERTY).is_some());
    assert!(
        EncoderHealth::probe(&element).is_none(),
        "a name match is not a type match"
    );
}

#[test]
fn the_watched_property_names_are_the_plugin_s_own_spelling() {
    // These two literals are the whole contract with `gstmppenc.c`; a typo here
    // is indistinguishable at runtime from "this plugin has no counters".
    assert_eq!(ENCODER_RESTARTS_PROPERTY, "encoder-restarts");
    assert_eq!(KERNEL_FAULTS_PROPERTY, "kernel-faults");
}

// The cases above prove the watch READS; these prove it is CONNECTED.

use std::sync::Arc;
use std::time::Duration;

use cerastream_core::config::Config;
use cerastream_hal::HardwareKind;
use cerastream_ipc::events::Event;
use cerastream_ipc::messages::StreamState;
use cerastream_ipc::EventBus;
use cerastream_transport::{Transport, TransportConfig, TransportError, TransportStats};

use super::buffering::LIVENESS_HEARTBEAT_MS;
use super::{Engine, Session};

struct StubTransport;

impl Transport for StubTransport {
    fn start(&self, _config: &TransportConfig) -> Result<(), TransportError> {
        Ok(())
    }

    fn send(&self, payload: &[u8]) -> Result<usize, TransportError> {
        Ok(payload.len())
    }

    fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }

    fn stop(&self) {}
}

/// A live session whose program encoder is the counter-bearing element, so the
/// production `observe_encoder_health()` / `active_encode()` paths run unmodified.
fn streaming_engine_with(encoder: &FaultingEncoder) -> (Engine, Session) {
    let element: gst::Element = encoder.clone().upcast();
    let mut session = Session::fake(Arc::new(StubTransport));
    session.encoder_health = EncoderHealth::probe(&element);
    session.encoder = Some(element);
    (
        Engine::new(Config::default(), HardwareKind::Generic),
        session,
    )
}

fn install(engine: &Engine, session: Session) {
    let mut inner = engine.inner.lock();
    inner.session = Some(session);
    inner.state = StreamState::Streaming;
}

#[test]
fn active_encode_reports_the_counters_and_omits_them_without_an_encoder() {
    if !init() {
        eprintln!("SKIP active_encode_reports_the_counters: gstreamer init failed");
        return;
    }
    let obj = FaultingEncoder::new();
    let (_engine, session) = streaming_engine_with(&obj);

    let clean = session.active_encode();
    assert_eq!(
        clean.encoder_restarts,
        Some(0),
        "a watched encoder makes a POSITIVE claim of zero restarts"
    );
    assert_eq!(clean.kernel_faults, Some(0));

    obj.set_counters(2, 6);
    assert_eq!(
        session.active_encode().encoder_restarts,
        Some(0),
        "the report is the last OBSERVED sample, not a fresh read under the lock"
    );
    session.observe_encoder_health();
    let after = session.active_encode();
    assert_eq!(after.encoder_restarts, Some(2));
    assert_eq!(after.kernel_faults, Some(6));

    // A passthrough session has no encoder at all: the counters must be ABSENT,
    // because a zero here would claim a clean encoder that does not exist.
    let passthrough = Session::fake_passthrough(Arc::new(StubTransport));
    let reported = passthrough.active_encode();
    assert_eq!(reported.encoder_restarts, None);
    assert_eq!(reported.kernel_faults, None);
}

#[tokio::test]
async fn the_supervision_heartbeat_polls_the_encoder_and_publishes_the_new_counts() {
    if !init() {
        eprintln!("SKIP the_supervision_heartbeat_polls_the_encoder: gstreamer init failed");
        return;
    }
    let obj = FaultingEncoder::new();
    let (engine, session) = streaming_engine_with(&obj);
    let bus = EventBus::new();
    let mut rx = bus.subscribe();
    engine.set_bus(bus);
    install(&engine, session);

    // The first tick is inside the heartbeat window and is rate-limited away —
    // asserted rather than assumed, so a heartbeat that fired every 200 ms loop
    // iteration (and polled the element 10x as often) would fail here.
    engine.liveness_status_tick();
    assert!(rx.try_recv().is_err(), "the heartbeat is rate-limited");

    obj.set_counters(1, 3);
    tokio::time::sleep(Duration::from_millis(LIVENESS_HEARTBEAT_MS + 100)).await;
    engine.liveness_status_tick();

    let env = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("a liveness status within 2s")
        .expect("event channel open");
    match &env.params {
        Event::Status { active_encode, .. } => {
            let encode = active_encode.as_ref().expect("a session-bearing status");
            assert_eq!(
                encode.encoder_restarts,
                Some(1),
                "the tick polled the live element, so the restart reached the wire"
            );
            assert_eq!(encode.kernel_faults, Some(3));
        }
        other => panic!("expected a streaming Status, got {other:?}"),
    }
}
