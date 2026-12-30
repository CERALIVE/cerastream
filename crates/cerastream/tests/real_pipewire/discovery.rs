use super::microphone::{plug_in, MICROPHONE};
use super::{engine_capture, session, AudioBackend, Fixture};
use cerastream_core::sources::{
    monitor::AudioDiscovery, DeviceEvent, DeviceMonitor, DeviceRegistry, NullSink,
    INITIAL_ENUMERATION_BOUND,
};
use gstreamer::{self as gst, prelude::*};
use rustix::process::Signal;
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

const SOURCE: &str = "cerastream-test-source";
const CLOCK: Fixture = Fixture::Clock {
    source_group: false,
};
type Registry = Arc<Mutex<DeviceRegistry>>;

fn switch(
    discovery: &AudioDiscovery,
    registry: &Registry,
    previous: Option<DeviceMonitor>,
    backend: AudioBackend,
) -> DeviceMonitor {
    let deadline = Instant::now() + INITIAL_ENUMERATION_BOUND;
    if let Some(mut monitor) = previous {
        monitor.stop_until(deadline).unwrap();
    }
    DeviceRegistry::clear_shared_audio(registry);
    let mut next = discovery.spawn(Arc::clone(registry), backend).unwrap();
    next.initialize_until(deadline).unwrap();
    assert!(next.wait_initial_enumeration(deadline.saturating_duration_since(Instant::now())));
    next
}

fn serials(registry: &Registry, name: &str) -> Vec<String> {
    registry
        .lock()
        .unwrap()
        .list()
        .into_iter()
        .filter_map(|device| device.pipewire_node.as_ref())
        .filter(|node| node.node_name.as_deref() == Some(name))
        .map(|node| node.object_serial.clone().expect("live serial"))
        .collect()
}

#[test]
fn daemon_replaced_during_alsa_restores_only_the_new_source_and_captures() {
    session::run(
        "discovery::daemon_replaced_during_alsa_restores_only_the_new_source_and_captures",
        CLOCK,
        |session| {
            const NEW: &str = "replacement-source";
            gst::init().unwrap();
            let provider = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider").unwrap();
            let discovery = AudioDiscovery::default();
            let registry = Arc::new(Mutex::new(DeviceRegistry::new(Arc::new(NullSink))));
            let first = switch(&discovery, &registry, None, AudioBackend::Pipewire);
            assert_eq!(serials(&registry, SOURCE).len(), 1);
            let alsa = switch(&discovery, &registry, Some(first), AudioBackend::Alsa);
            session.replace_clock_daemon(Some(NEW));
            let mut restored = switch(&discovery, &registry, Some(alsa), AudioBackend::Pipewire);
            assert!(serials(&registry, SOURCE).is_empty());
            assert_eq!(serials(&registry, NEW).len(), 1);
            let target = registry.lock().unwrap().pipewire_target(NEW).unwrap();
            assert_eq!(target, NEW);
            let (capture, program, heard) = engine_capture(&target);
            capture.play();
            program.play();
            heard
                .recv_timeout(session::BUDGET)
                .expect("replacement PCM");
            session.graph.wait_heard(NEW);
            drop(program);
            drop(capture);
            restored
                .stop_until(Instant::now() + INITIAL_ENUMERATION_BOUND)
                .unwrap();
            drop(discovery);
            assert!(!provider.is_started());
        },
    );
}

fn set_default(provider: &gst::DeviceProvider, name: &str) {
    let value = format!(r#"{{"name":"{name}"}}"#);
    assert!(Command::new("timeout")
        .args([
            "5",
            "pw-metadata",
            "0",
            "default.audio.source",
            &value,
            "Spa:String:JSON",
        ])
        .status()
        .unwrap()
        .success());
    let output = Command::new("timeout")
        .args(["5", "pw-metadata", "0", "default.audio.source"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().contains(&value));

    // Some host plugins do not replace the virtual device on metadata
    // changes. Reproduce the target's list replacement, leaving the native
    // node's original pointer intact for the real unplug below.
    let current = native_mic(provider);
    let mut props = current.properties().unwrap();
    let selected = name == MICROPHONE;
    if props.get::<bool>("is-default").unwrap() != selected {
        props.set("is-default", selected);
        let changed = gst::glib::Object::builder_with_type(current.type_())
            .property("display-name", current.display_name())
            .property("device-class", current.device_class())
            .property("caps", current.caps().unwrap())
            .property("properties", props)
            .build()
            .downcast::<gst::Device>()
            .unwrap();
        provider.device_changed(&changed, &current);
        assert_eq!(native_mic(provider), changed);
    }
}

fn native_mic(provider: &gst::DeviceProvider) -> gst::Device {
    provider
        .devices()
        .into_iter()
        .find(|device| {
            device
                .properties()
                .is_some_and(|props| props.get::<String>("node.name").as_deref() == Ok(MICROPHONE))
        })
        .expect("native microphone")
}

fn await_mic(events: &mpsc::Receiver<DeviceEvent>, tag: &str) -> String {
    let deadline = Instant::now() + session::BUDGET;
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if let Some(node) = &event.device().pipewire_node {
            if node.node_name.as_deref() == Some(MICROPHONE) && event.tag() == tag {
                return node.object_serial.clone().unwrap();
            }
        }
    }
}

#[test]
fn unplugged_former_default_stays_absent_until_a_fresh_serial_arrives() {
    session::run(
        "discovery::unplugged_former_default_stays_absent_until_a_fresh_serial_arrives",
        CLOCK,
        |session| {
            gst::init().unwrap();
            let (tx, events) = mpsc::channel();
            let registry = Arc::new(Mutex::new(DeviceRegistry::new(Arc::new(tx))));
            let discovery = AudioDiscovery::default();
            let first = switch(&discovery, &registry, None, AudioBackend::Pipewire);
            let (mic, _input) = plug_in();
            session.graph.wait_node(MICROPHONE);
            let serial = await_mic(&events, "device-added");
            let provider = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider").unwrap();
            let original = native_mic(&provider);
            set_default(&provider, MICROPHONE);
            set_default(&provider, SOURCE);
            let cached = native_mic(&provider);
            assert_ne!(cached, original);
            mic.stop(Signal::KILL);
            assert_eq!(await_mic(&events, "device-removed"), serial);
            assert_eq!(native_mic(&provider), cached);
            assert!(serials(&registry, MICROPHONE).is_empty());
            let alsa = switch(&discovery, &registry, Some(first), AudioBackend::Alsa);
            assert!(serials(&registry, MICROPHONE).is_empty());
            let restored = switch(&discovery, &registry, Some(alsa), AudioBackend::Pipewire);
            assert_eq!(native_mic(&provider), cached, "healthy provider restarted");
            assert!(serials(&registry, MICROPHONE).is_empty());
            assert_eq!(serials(&registry, SOURCE).len(), 1);
            let (_fresh, _input) = plug_in();
            let fresh = await_mic(&events, "device-added");
            assert_ne!(fresh, serial);
            assert_eq!(serials(&registry, MICROPHONE), std::slice::from_ref(&fresh));
            let again = switch(&discovery, &registry, Some(restored), AudioBackend::Alsa);
            let _last = switch(&discovery, &registry, Some(again), AudioBackend::Pipewire);
            assert_eq!(serials(&registry, MICROPHONE), [fresh]);
        },
    );
}

#[test]
fn empty_and_unavailable_providers_are_not_pinned() {
    session::run(
        "discovery::empty_and_unavailable_providers_are_not_pinned",
        CLOCK,
        |session| {
            gst::init().unwrap();
            let provider = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider").unwrap();
            let discovery = AudioDiscovery::default();
            let registry = Arc::new(Mutex::new(DeviceRegistry::new(Arc::new(NullSink))));
            session.replace_clock_daemon(None);
            let mut empty = switch(&discovery, &registry, None, AudioBackend::Pipewire);
            assert!(provider.is_started());
            assert!(provider.devices().is_empty());
            assert!(registry.lock().unwrap().is_empty());
            empty
                .stop_until(Instant::now() + INITIAL_ENUMERATION_BOUND)
                .unwrap();
            assert!(!provider.is_started());

            session.finish();
            let deadline = Instant::now() + INITIAL_ENUMERATION_BOUND;
            let mut missing = discovery
                .spawn(Arc::clone(&registry), AudioBackend::Pipewire)
                .unwrap();
            // With other providers installed GStreamer can still start the monitor.
            match missing.initialize_until(deadline) {
                Ok(()) => assert!(missing
                    .wait_initial_enumeration(deadline.saturating_duration_since(Instant::now()))),
                Err(error) => assert!(error.starts_with("device monitor start:"), "{error}"),
            }
            missing.stop_until(deadline).unwrap();
            assert!(!provider.is_started());
            assert!(registry.lock().unwrap().is_empty());

            session.replace_clock_daemon(Some(SOURCE));
            let _returned = switch(&discovery, &registry, None, AudioBackend::Pipewire);
            assert_eq!(serials(&registry, SOURCE).len(), 1);
        },
    );
}

#[test]
fn expired_startup_releases_the_retained_device_off_the_caller() {
    session::run(
        "discovery::expired_startup_releases_the_retained_device_off_the_caller",
        CLOCK,
        |_| {
            gst::init().unwrap();
            let provider = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider").unwrap();
            let discovery = AudioDiscovery::default();
            let registry = Arc::new(Mutex::new(DeviceRegistry::new(Arc::new(NullSink))));
            let mut first = switch(&discovery, &registry, None, AudioBackend::Pipewire);
            first
                .stop_until(Instant::now() + INITIAL_ENUMERATION_BOUND)
                .unwrap();
            let (send, released) = mpsc::channel();
            provider
                .devices()
                .into_iter()
                .next()
                .unwrap()
                .add_weak_ref_notify(move || {
                    let _ = send.send(std::thread::current().id());
                });
            DeviceRegistry::clear_shared_audio(&registry);
            let mut late = discovery
                .spawn(Arc::clone(&registry), AudioBackend::Alsa)
                .unwrap();
            assert_eq!(
                late.initialize_until(Instant::now()).unwrap_err(),
                "device-monitor startup timed out"
            );
            late.stop_until(Instant::now() + INITIAL_ENUMERATION_BOUND)
                .unwrap();
            assert!(registry.lock().unwrap().is_empty());
            assert!(provider.is_started());
            assert!(released.try_recv().is_err());
            drop(discovery);
            assert!(!provider.is_started());
            assert_ne!(released.try_recv().unwrap(), std::thread::current().id());
        },
    );
}
