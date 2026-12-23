use super::*;
use crate::engine::held_devices::leg_input_kind;
use cerastream_core::sources::SourceSpec;

const ORIGINAL: &str = "image/jpeg,width=1280,height=720,framerate=25/1";
const FASTER: &str = "image/jpeg,width=1280,height=720,framerate=30/1";

fn spare(id: &str, inventory: &str) -> DiscoveredDevice {
    gst::init().unwrap();
    let mut camera =
        DiscoveredDevice::video("spare", id).with_probed_caps(&inventory.parse().unwrap());
    camera.platform_hints.vendor_id = Some("0x19f7".into());
    camera.platform_hints.product_id = Some("0x0080".into());
    camera
}

struct Rig {
    engine: Engine,
    attempts: Opened,
    accepts: Arc<parking_lot::Mutex<gst::Caps>>,
}

impl Rig {
    fn start(inventory: &str, accepts: &str) -> Self {
        let camera = spare("node-a", inventory);
        let mut engine = Engine::new(Config::default(), HardwareKind::Generic);
        let attempts = Opened::default();
        let log = attempts.clone();
        let accepts = Arc::new(parking_lot::Mutex::new(
            accepts.parse::<gst::Caps>().unwrap(),
        ));
        let actual = accepts.clone();
        engine.test_source_probe = Some(Arc::new(move |build, device| {
            if device.id == "front" {
                return true;
            }
            let source = SourceSpec::build(leg_input_kind(build, device).unwrap());
            let (_, caps) = source
                .elements
                .iter()
                .flat_map(|e| &e.props)
                .find(|(key, _)| key == "caps")
                .unwrap();
            log.lock().push(caps.clone());
            !actual
                .lock()
                .intersect(&caps.parse::<gst::Caps>().unwrap())
                .is_empty()
        }));
        engine.set_test_leg_realizer(Arc::new(playable));
        *engine.device_registry_guard() = registry_with_devices(vec![camera, Self::front()]);
        let params = serde_json::from_value(serde_json::json!({
            "pipeline":"auto","input_id":"front","resolution":"1280x720","framerate":25,
            "video_passthrough":"off","audio":{"mode":"none"},
            "srt":{"host":"127.0.0.1","port":9000,"latency_ms":200},
            "bitrate":{"min_bitrate":500,"max_bitrate":3000,"balancer":"fixed"}
        }))
        .unwrap();
        let session = engine.build_session(&params).unwrap();
        engine.inner.lock().session = Some(session);
        Self {
            engine,
            attempts,
            accepts,
        }
    }

    fn front() -> DiscoveredDevice {
        DiscoveredDevice::video("front", "front").with_probed_caps(&ORIGINAL.parse().unwrap())
    }

    fn live(&self, id: &str) -> bool {
        let inner = self.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        session
            .legs
            .iter()
            .any(|leg| leg.is_capture && leg.id == id)
    }

    fn move_to(&self, id: &str, inventory: &str, accepts: &str) {
        *self.engine.device_registry_guard() = registry_with_devices(vec![Self::front()]);
        self.engine.capture_rebind_tick();
        *self.accepts.lock() = accepts.parse().unwrap();
        *self.engine.device_registry_guard() =
            registry_with_devices(vec![Self::front(), spare(id, inventory)]);
        self.engine.capture_rebind_tick();
    }
}

#[test]
fn inside_a_fraction_range_the_original_request_opens_first() {
    let range = "image/jpeg,width=1280,height=720,framerate=(fraction)[15/1,30000/1001]";
    let rig = Rig::start(range, range);
    assert_eq!(*rig.attempts.lock(), [ORIGINAL]);
    assert!(rig.live("node-a"));
}

#[test]
fn retries_never_use_range_endpoints_or_partial_lists() {
    for inventory in [
        "image/jpeg,width=1280,height=720,framerate=(fraction)[30/1,60/1]",
        "image/jpeg,width=(int)[640,1280],height=720,framerate=30/1",
        "image/jpeg,width=1280,height=720,framerate=(fraction){30/1,[40/1,60/1]}",
        "image/jpeg,width=1280,height=720,framerate=30000/1001",
    ] {
        let rig = Rig::start(inventory, FASTER);
        rig.engine.capture_rebind_tick();
        rig.engine.capture_rebind_tick();
        assert_eq!(*rig.attempts.lock(), [ORIGINAL; 3], "{inventory}");
        assert!(!rig.live("node-a"));
    }
}

#[test]
fn discrete_retry_uses_30_not_the_unlisted_2997_preset_fraction() {
    let list = "image/jpeg,width=1280,height=720,framerate=(fraction){30000/1001,30/1}";
    let rig = Rig::start(list, list);
    rig.engine.capture_rebind_tick();
    assert_eq!(*rig.attempts.lock(), [ORIGINAL, FASTER]);
    assert!(rig.live("node-a"));
}

#[test]
fn successful_listed_retry_does_not_raise_the_request_on_either_move() {
    for returned in [
        "image/jpeg,width=1280,height=720",
        "image/jpeg,width=1280,height=720,framerate=(fraction){25/1,30/1}",
    ] {
        let rig = Rig::start(ORIGINAL, ORIGINAL);
        assert!(rig.live("node-a"));
        rig.move_to("node-c", FASTER, FASTER);
        rig.engine.capture_rebind_tick();
        assert!(rig.live("node-c"));
        {
            let inner = rig.engine.inner.lock();
            let ctx = inner.session.as_ref().unwrap().rebind.as_ref().unwrap();
            let stored = ctx.builds["node-c"].leg_build().overrides;
            assert_eq!(stored, ctx.builds["front"].leg_build().overrides);
        }
        rig.move_to("node-a", returned, ORIGINAL);
        assert_eq!(*rig.attempts.lock(), [ORIGINAL, ORIGINAL, FASTER, ORIGINAL]);
        assert!(rig.live("node-a"));
    }
}

#[test]
fn stale_inventory_does_not_displace_a_working_request() {
    let rig = Rig::start("image/jpeg,width=1920,height=1080,framerate=25/1", ORIGINAL);
    assert_eq!(*rig.attempts.lock(), [ORIGINAL]);
    assert!(rig.live("node-a"));
}

#[test]
fn rejected_substitute_returns_to_original_without_an_inventory_change() {
    let rig = Rig::start(FASTER, "image/jpeg,width=1280,height=720,framerate=15/1");
    rig.engine.capture_rebind_tick();
    assert!(!rig.live("node-a"));
    *rig.accepts.lock() = ORIGINAL.parse().unwrap();
    rig.engine.capture_rebind_tick();
    assert_eq!(*rig.attempts.lock(), [ORIGINAL, FASTER, ORIGINAL]);
    assert!(rig.live("node-a"));
}
