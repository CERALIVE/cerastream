use super::*;
use cerastream_core::config::Config;
use cerastream_core::sources::{spec::audio_capture_source, DiscoveredDevice};
use cerastream_hal::HardwareKind;
use cerastream_ipc::{handle_method, Dispatch, HandshakeConfig};
use gst::prelude::*;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::sync::mpsc;
use tempfile::TempDir;

pub(super) struct ObservationPause {
    pub(super) reached: tokio::sync::oneshot::Sender<()>,
    pub(super) resume: mpsc::Receiver<()>,
}

impl ObservationPause {
    fn install(engine: &Engine) -> (tokio::sync::oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (reached, observe) = tokio::sync::oneshot::channel();
        let (proceed, resume) = mpsc::channel();
        *engine.mic_proof.as_ref().unwrap().after_snapshot.lock() = Some(Self { reached, resume });
        (observe, proceed)
    }
}

const RULE: Qualification = Qualification {
    family: ["abcd", "0123"],
    revision: "0100",
    configuration: "1",
    interface: "01",
    pcm: 0,
    prefix: "report-",
    length: 12,
    stand_ins: &["report-43789"],
};
static RULES: &[Qualification] = &[
    RULE,
    Qualification {
        revision: "0101",
        interface: "02",
        pcm: 1,
        ..RULE
    },
];
// HMAC-SHA256 independently computed with Python hmac for the two fixture reports.
pub(in crate::engine) const FIRST: &str =
    "mic-report-v1:0daeb27e52deecaf6688ec8665d3c1f31d2fe432879d45a6a02ad776a0c29c73";
pub(in crate::engine) const SECOND: &str =
    "mic-report-v1:dbe9a57f694d57586f131f0eec42a00a9818fbf9de25976590ca30cde32d9a38";

pub(in crate::engine) struct Fixture(TempDir);

impl Fixture {
    pub(in crate::engine) fn new() -> Self {
        let this = Self(tempfile::tempdir().unwrap());
        for dir in [
            "sys/class/sound",
            "sys/bus/usb/devices",
            "run/udev/data",
            "cerastream",
        ] {
            fs::create_dir_all(this.0.path().join(dir)).unwrap();
        }
        let path = this.0.path().join("cerastream/mic-route-proof.key");
        fs::write(&path, [7; 32]).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        this
    }

    pub(in crate::engine) fn root(&self) -> &Path {
        self.0.path()
    }

    fn usb(&self, port: u32, rule: &Qualification, report: &str) -> PathBuf {
        let usb = self.root().join(format!("sys/devices/usb4/4-{port}"));
        fs::create_dir_all(&usb).unwrap();
        for (file, value) in [
            ("uevent", "DEVTYPE=usb_device"),
            ("idVendor", rule.family[0]),
            ("idProduct", rule.family[1]),
            ("bcdDevice", rule.revision),
            ("bConfigurationValue", rule.configuration),
            ("serial", report),
            ("busnum", "4"),
            ("devnum", &port.to_string()),
        ] {
            fs::write(usb.join(file), format!("{value}\n")).unwrap();
        }
        symlink(
            &usb,
            self.root().join(format!("sys/bus/usb/devices/4-{port}")),
        )
        .unwrap();
        usb
    }

    fn pcm(&self, usb: &Path, card: u32, id: &str, rule: &Qualification, report: &str) {
        let interface = usb.join(format!("interface-{}", rule.interface));
        let card_path = interface.join(format!("sound/card{card}"));
        let pcm = format!("pcmC{card}D{}c", rule.pcm);
        let control = format!("controlC{card}");
        let sound = self.root().join("sys/class/sound");
        for name in [&pcm, &control] {
            fs::create_dir_all(card_path.join(name)).unwrap();
            if !sound.join(name).exists() {
                symlink(card_path.join(name), sound.join(name)).unwrap();
            }
        }
        if !sound.join(format!("card{card}")).exists() {
            symlink(&card_path, sound.join(format!("card{card}"))).unwrap();
            symlink(&interface, card_path.join("device")).unwrap();
        }
        fs::write(interface.join("bInterfaceNumber"), rule.interface).unwrap();
        if interface.join("driver").symlink_metadata().is_err() {
            symlink(
                "/sys/bus/usb/drivers/snd-usb-audio",
                interface.join("driver"),
            )
            .unwrap();
        }
        fs::write(card_path.join("id"), id).unwrap();
        fs::write(card_path.join(&control).join("dev"), format!("116:{card}")).unwrap();
        let [vendor, product] = rule.family;
        fs::write(self.root().join(format!("run/udev/data/c116:{card}")), format!(
            "I:17\nE:ID_BUS=usb\nE:ID_VENDOR_ID={vendor}\nE:ID_MODEL_ID={product}\nE:ID_USB_INTERFACE_NUM={}\nE:ID_SERIAL_SHORT={report}\n", rule.interface
        )).unwrap();
    }

    fn engine(&self) -> Engine {
        self.engine_for(RULES)
    }

    fn engine_for(&self, rules: &'static [Qualification]) -> Engine {
        // Generic encodes the program with x264, which asks for huge pages. When the
        // host has none free, the kernel compacts memory inside the encoder's first
        // frames: over a second instead of milliseconds. A Stop that lands there waits
        // for the encoder and can pass its limit. Supported boards encode in hardware.
        rustix::thread::disable_transparent_huge_pages(true).unwrap();
        let mut cfg = Config::default();
        cfg.audio.backend = AudioBackend::Alsa;
        let mut engine = Engine::new(cfg, HardwareKind::Generic);
        let parent = File::open(self.root()).unwrap();
        let key = key::load_key(&parent, rustix::process::geteuid().as_raw()).unwrap();
        engine.mic_proof = ProofState::new(self.root(), rules, key).map(Arc::new);
        assert!(
            !engine.mic_routes_ready(),
            "a key and rules cannot stand in for a ready monitor"
        );
        engine
            .install_test_audio_monitor(Arc::new(SyntheticMonitor))
            .unwrap();
        engine
    }

    pub(in crate::engine) fn routed_engine(&self, backend: AudioBackend) -> Engine {
        use cerastream_core::sources::PipeWireNodeIdentity;

        let usb = self.usb(1, &RULE, "report-52840");
        self.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
        let mut row = DiscoveredDevice::audio("Fixture mic", "hw:4,0")
            .with_alsa_card_id("Mic4")
            .with_id("hw:CARD=Mic4");
        let engine = self.engine();
        if backend == AudioBackend::Pipewire {
            fs::write(
                self.root().join("run/udev/data/+sound:card4"),
                "I:91\nE:ID_BUS=usb\nE:ID_SERIAL=Fixture_Mic_report-52840\nE:ID_SERIAL_SHORT=report-52840\nE:ID_PATH=usb-fixture-1\n",
            )
            .unwrap();
            engine.cfg.lock().audio.backend = backend;
            engine.apply_audio_backend(backend).unwrap();
            row = row.with_pipewire_node(PipeWireNodeIdentity {
                node_name: Some("alsa_input.fixture.pro-input-0".into()),
                alsa_card_id: Some("Mic4".into()),
                alsa_card_index: Some("4".into()),
                object_serial: Some("77".into()),
                ..Default::default()
            });
            fs::write(
                self.root().join("pipewire.json"),
                fixture_pipewire().to_string(),
            )
            .unwrap();
        }
        {
            let mut registry = engine.device_registry_guard();
            let now = std::time::Instant::now();
            registry.observe_added(row, now);
            let settled = now + registry.debounce_window();
            registry.flush(settled);
        }
        engine
    }

    pub(in crate::engine) fn add_second_card(&self, engine: &Engine) {
        let usb = self.usb(2, &RULES[1], "report-39751");
        self.pcm(&usb, 5, "Mic5", &RULES[1], "report-39751");
        self.list_card(
            engine,
            DiscoveredDevice::audio("Second", "hw:5,1")
                .with_id("hw:CARD=Mic5")
                .with_alsa_card_id("Mic5"),
        );
    }

    pub(in crate::engine) fn list_card(&self, engine: &Engine, row: DiscoveredDevice) {
        let mut registry = engine.device_registry_guard();
        let now = std::time::Instant::now();
        registry.observe_added(row, now);
        let settled = now + registry.debounce_window();
        registry.flush(settled);
    }

    pub(in crate::engine) fn set_transport(
        &self,
        engine: &mut Engine,
        transport: Arc<dyn cerastream_transport::Transport>,
    ) {
        Arc::get_mut(engine.mic_proof.as_mut().unwrap())
            .unwrap()
            .synthetic_transport = Some(transport);
    }

    pub(in crate::engine) fn next_usb_address(&self) {
        fs::write(self.root().join("sys/devices/usb4/4-1/devnum"), "9\n").unwrap();
    }

    pub(in crate::engine) fn recycle_first_card(&self) {
        self.next_usb_address();
        fs::write(
            self.root().join("sys/devices/usb4/4-1/serial"),
            "report-39751\n",
        )
        .unwrap();
        let control = self.root().join("run/udev/data/c116:4");
        let row = fs::read_to_string(&control).unwrap();
        fs::write(control, row.replace("report-52840", "report-39751")).unwrap();
    }

    pub(in crate::engine) fn add_second_pipewire_card(&self) {
        let usb = self.usb(2, &RULES[1], "report-39751");
        self.pcm(&usb, 5, "Mic5", &RULES[1], "report-39751");
        fs::write(
            self.root().join("run/udev/data/+sound:card5"),
            "I:92\nE:ID_BUS=usb\nE:ID_SERIAL=Fixture_Other_report-39751\nE:ID_SERIAL_SHORT=report-39751\nE:ID_PATH=usb-fixture-2\n",
        )
        .unwrap();
        let mut graph = fixture_pipewire();
        let mut device = graph[1].clone();
        device["id"] = json!(14);
        let props = &mut device["info"]["props"];
        props["object.serial"] = json!(56);
        props["api.alsa.card"] = json!(5);
        props["device.bus-path"] = json!("usb-fixture-2");
        props["device.serial"] = json!("Fixture_Other_report-39751");
        props["device.plugged.usec"] = json!(92);
        props["device.sysfs.path"] = json!("/devices/usb4/4-2/interface-02/sound/card5");
        let mut second = graph[2].clone();
        second["id"] = json!(13);
        let props = &mut second["info"]["props"];
        props["device.id"] = json!(14);
        props["node.name"] = json!("alsa_input.other");
        props["object.serial"] = json!(78);
        props["api.alsa.pcm.card"] = json!(5);
        props["api.alsa.path"] = json!("hw:5,1");
        graph.as_array_mut().unwrap().extend([device, second]);
        fs::write(self.root().join("pipewire.json"), graph.to_string()).unwrap();
    }

    pub(in crate::engine) fn repoint_pipewire_roster(&self, engine: &Engine) {
        self.add_second_pipewire_card();
        self.list_card(
            engine,
            DiscoveredDevice::audio("Other source", "alsa_input.other")
                .with_id("hw:CARD=Mic4")
                .with_pipewire_node(cerastream_core::sources::PipeWireNodeIdentity {
                    node_name: Some("alsa_input.other".into()),
                    object_serial: Some("78".into()),
                    alsa_card_id: Some("Mic4".into()),
                    ..Default::default()
                }),
        );
    }

    pub(in crate::engine) fn open_with(
        &self,
        engine: &Engine,
        open: impl Fn(&cerastream_core::graph::ElementSpec) -> Result<gst::Element, EngineError>
            + Send
            + Sync
            + 'static,
    ) {
        *engine.mic_proof.as_ref().unwrap().synthetic_source.lock() = Some(Arc::new(open));
    }

    pub(in crate::engine) fn replace_after_probe(
        &self,
        backend: AudioBackend,
        source: &gst::Element,
    ) {
        match backend {
            AudioBackend::Pipewire => {
                let path = self.root().join("pipewire.json");
                source.add_weak_ref_notify(move || {
                    let mut graph = fixture_pipewire();
                    graph[2]["info"]["props"]["object.serial"] = json!(88);
                    fs::write(path, graph.to_string()).unwrap();
                });
            }
            AudioBackend::Alsa => {
                let path = self.root().join("run/udev/data/c116:4");
                source.add_weak_ref_notify(move || {
                    let report = fs::read_to_string(&path).unwrap();
                    fs::write(path, report.replace("I:17\n", "I:18\n")).unwrap();
                });
            }
        }
    }
}

struct SyntheticMonitor;

impl audio_backend::AudioMonitorFactory for SyntheticMonitor {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<DeviceRegistry>>,
        _: AudioBackend,
    ) -> Result<Box<dyn audio_backend::AudioMonitorHandle>, String> {
        Ok(Box::new(Self))
    }
}

impl audio_backend::AudioMonitorHandle for SyntheticMonitor {
    fn wait_initial_enumeration(&self, _: Duration) -> bool {
        true
    }
    fn stop(&mut self) {}
}

fn request(audio: Value, operation: Value) -> Value {
    json!({"audio":audio,"network":true,"operation":operation})
}

async fn dispatch(engine: &Engine, request: Value) -> Value {
    let reply = handle_method(
        engine,
        &HandshakeConfig::default(),
        true,
        "check-mic-routes",
        Some(request),
    )
    .await
    .expect("valid method request");
    let Dispatch::Reply(value) = reply else {
        panic!("expected application reply")
    };
    value
}

fn verify(proof: &str) -> Value {
    json!({"kind":"verify","expected":[proof]})
}

#[tokio::test]
async fn supported_dispatch_checks_explicit_pcm_batch_order_and_never_certifies_pipewire() {
    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    f.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
    let usb = f.usb(2, &RULES[1], "report-39751");
    f.pcm(&usb, 5, "Mic5", &RULES[1], "report-39751");
    f.usb(
        3,
        &Qualification {
            family: ["0001", "0002"],
            ..RULE
        },
        "other",
    );
    let engine = f.engine();
    assert!(engine
        .capabilities_impl()
        .unwrap()
        .features
        .unwrap()
        .iter()
        .any(|t| t == "mic-route-check"));
    let registry = engine.device_registry();
    {
        let mut events = registry.lock().unwrap();
        let now = std::time::Instant::now();
        for selector in ["hw:CARD=Mic5,DEV=1", "plughw:4,0", "hw:4,0"] {
            events.observe_added(
                DiscoveredDevice::audio(selector, selector).with_id(selector),
                now,
            );
        }
        let settled = now + events.debounce_window();
        events.flush(settled);
    }
    let mix = json!({"mode":"default","inputs":[
        {"input_id":"embedded","tracks":[1]},
        {"input_id":"source","device":"hw:CARD=Mic5,DEV=1","tracks":[1],"mute":true},
        {"input_id":"line-two","device":"plughw:4,0","tracks":[1]},
        {"input_id":"silent-source","tracks":[2],"silent":true}
    ]});
    let (mix_request, value) = (
        request(mix, json!({"kind":"admit"})),
        json!({"status":"checked","proofs":[SECOND,FIRST]}),
    );
    assert_eq!(dispatch(&engine, mix_request.clone()).await, value);
    let mixed: CheckMicRoutesParams = serde_json::from_value(mix_request).unwrap();
    let legs = local_legs(&mixed).unwrap();
    assert_eq!(legs, ["hw:CARD=Mic5,DEV=1", "plughw:4,0"]);
    // Ordinary ALSA selection forwards aliases unchanged; Check proves a
    // native route independently. Neither assertion is a verified source open.
    for selector in &legs {
        let guards = registry.lock().unwrap();
        let resolved = resolve_audio_device(AudioBackend::Alsa, selector, &guards).unwrap();
        assert_eq!(
            audio_capture_source(AudioBackend::Alsa, resolved.target()).prop_value("device"),
            Some(selector.as_str())
        );
    }
    for (selector, result) in [
        (
            "hw:CARD=Mic4,DEV=0",
            json!({"status":"checked","proofs":[FIRST]}),
        ),
        ("plughw:4,0", json!({"status":"checked","proofs":[FIRST]})),
        ("hw:CARD=Mic4", json!({"status":"unavailable"})),
        ("plughw:4", json!({"status":"unavailable"})),
        ("hw:4,1", json!({"status":"unavailable"})),
        ("default", json!({"status":"unavailable"})),
    ] {
        let (resolved, _) =
            super::super::audio::resolve_selected_audio(AudioBackend::Alsa, selector, &registry)
                .unwrap();
        assert_eq!(
            audio_capture_source(AudioBackend::Alsa, resolved.target()).prop_value("device"),
            Some(selector)
        );
        assert_eq!(
            dispatch(&engine, request(json!({"device":selector}), verify(FIRST))).await,
            result
        );
    }
    assert_eq!(
        dispatch(
            &engine,
            request(
                json!({
                    "inputs":[{"input_id":"source","device":"plughw:4,0","tracks":[1]},
                        {"input_id":"alias","device":"hw:4,0","tracks":[2]}]
                }),
                json!({"kind":"admit"})
            )
        )
        .await,
        json!({"status":"checked","proofs":[FIRST,FIRST]})
    );
    engine.cfg.lock().audio.backend = AudioBackend::Pipewire;
    engine.apply_audio_backend(AudioBackend::Pipewire).unwrap();
    assert!(engine
        .capabilities_impl()
        .unwrap()
        .features
        .unwrap()
        .iter()
        .any(|t| t == "mic-route-check"));
    assert_eq!(
        dispatch(
            &engine,
            request(
                json!({"device":"hw:4,0","backend":"pipewire"}),
                verify(FIRST)
            )
        )
        .await,
        json!({"status":"unavailable"})
    );
    assert_eq!(
        dispatch(
            &engine,
            request(json!({"device":"hw:4,0","backend":"alsa"}), verify(FIRST))
        )
        .await,
        json!({"status":"checked","proofs":[FIRST]})
    );
}

#[tokio::test]
async fn supported_dispatch_counts_usb_attachments_even_without_pcm_and_across_route_tuples() {
    let f = Fixture::new();
    let original = f.usb(1, &RULE, "report-52840");
    f.pcm(&original, 4, "Mic4", &RULE, "report-52840");
    let engine = f.engine();
    let make_request = || request(json!({"device":"hw:CARD=Mic4,DEV=0"}), verify(FIRST));
    let stored = dispatch(
        &engine,
        request(json!({"device":"hw:4,0"}), json!({"kind":"admit"})),
    )
    .await;
    assert_eq!(stored, json!({"status":"checked","proofs":[FIRST]}));
    assert!(!stored.to_string().contains("report-52840"));

    let other = f.usb(2, &RULES[1], "report-52840");
    assert_eq!(
        dispatch(&engine, make_request()).await,
        json!({"status":"unavailable"})
    );
    f.pcm(&other, 5, "Mic5", &RULES[1], "report-52840");
    assert_eq!(
        dispatch(&engine, make_request()).await,
        json!({"status":"ambiguous"})
    );
    fs::remove_file(f.root().join("run/udev/data/c116:5")).unwrap();
    assert_eq!(
        dispatch(&engine, make_request()).await,
        json!({"status":"unavailable"})
    );
    fs::remove_file(f.root().join("sys/bus/usb/devices/4-2")).unwrap();
    for path in ["card5", "controlC5", "pcmC5D1c"] {
        fs::remove_file(f.root().join("sys/class/sound").join(path)).unwrap();
    }
    let unsupported = f.usb(
        9,
        &Qualification {
            revision: "9999",
            ..RULE
        },
        "report-52840",
    );
    f.pcm(&unsupported, 9, "Mic9", &RULE, "report-52840");
    assert_eq!(
        dispatch(&engine, make_request()).await,
        json!({"status":"unavailable"})
    );
    fs::remove_file(f.root().join("sys/bus/usb/devices/4-9")).unwrap();
    for path in [
        "card9",
        "controlC9",
        "pcmC9D0c",
        "card4",
        "controlC4",
        "pcmC4D0c",
    ] {
        fs::remove_file(f.root().join("sys/class/sound").join(path)).unwrap();
    }
    fs::remove_file(f.root().join("sys/bus/usb/devices/4-1")).unwrap();
    fs::remove_file(f.root().join("run/udev/data/c116:4")).unwrap();
    // Recreate ALSA and udev objects for an attachment on another port.
    let replacement = f.usb(3, &RULE, "report-52840");
    f.pcm(&replacement, 4, "Mic4", &RULE, "report-52840");
    let cold = f.engine();
    assert_eq!(dispatch(&cold, make_request()).await, stored);
    fs::write(replacement.join("serial"), "report-39751\n").unwrap();
    assert_eq!(
        dispatch(&cold, make_request()).await,
        json!({"status":"unavailable"})
    );
    fs::write(f.root().join("run/udev/data/c116:4"),
        "I:19\nE:ID_BUS=usb\nE:ID_VENDOR_ID=abcd\nE:ID_MODEL_ID=0123\nE:ID_USB_INTERFACE_NUM=01\nE:ID_SERIAL_SHORT=report-39751\n").unwrap();
    assert_eq!(
        dispatch(&cold, make_request()).await,
        json!({"status":"mismatch"})
    );
    let (entered, resume) = ObservationPause::install(&cold);
    let check = dispatch(&cold, request(json!({"device":"hw:4,0"}), verify(SECOND)));
    let change = async {
        entered.await.unwrap();
        let path = f.root().join("run/udev/data/c116:4");
        let new_record = fs::read_to_string(&path).unwrap().replace("I:19", "I:20");
        fs::write(path, new_record).unwrap();
        resume.send(()).unwrap();
    };
    let (reply, ()) = tokio::join!(check, change);
    assert_eq!(reply, json!({"status":"unavailable"}));
    assert_eq!(
        dispatch(&cold, request(json!({"device":"hw:4,0"}), verify(SECOND))).await,
        json!({"status":"checked","proofs":[SECOND]})
    );
}

pub(in crate::engine) fn fixture_pipewire() -> Value {
    json!([
        {"id":0,"type":"PipeWire:Interface:Core","info":{"cookie":31}},
        {"id":11,"type":"PipeWire:Interface:Device","info":{"props":{
            "object.serial": 55, "device.api":"alsa", "api.alsa.card":4,
            "device.bus":"usb", "device.bus-path":"usb-fixture-1",
            "device.serial":"Fixture_Mic_report-52840", "device.plugged.usec":91,
            "device.sysfs.path":"/devices/usb4/4-1/interface-01/sound/card4"
        },"params":{"Profile":[{"index":3,"name":"pro-audio"}],"Route":[]}}},
        {"id":12,"type":"PipeWire:Interface:Node","info":{"props":{
            "object.serial":77, "device.id":11,"media.class":"Audio/Source",
            "node.name":"alsa_input.fixture.pro-input-0", "api.alsa.pcm.card":4,
            "api.alsa.pcm.stream":"capture", "api.alsa.path":"hw:4,0",
            "card.profile.device":0, "device.profile.name":"pro-input-0"
        }}}
    ])
}

#[tokio::test]
async fn synthetic_pipewire_dispatch_requires_the_current_source_device_and_pcm() {
    let f = Fixture::new();
    let engine = f.routed_engine(AudioBackend::Pipewire);
    let dump_path = f.root().join("pipewire.json");
    let mut graph = fixture_pipewire();
    let query = || request(json!({"device":"hw:CARD=Mic4"}), verify(FIRST));
    fs::write(&dump_path, graph.to_string()).unwrap();
    assert_eq!(
        dispatch(&engine, query()).await,
        json!({"status":"checked","proofs":[FIRST]})
    );
    assert_eq!(
        dispatch(
            &engine,
            request(json!({"device":"hw:CARD=Mic4,DEV=1"}), verify(FIRST))
        )
        .await,
        json!({"status":"unavailable"})
    );
    graph[2]["info"]["props"]["api.alsa.path"] = json!("hw:4,1");
    fs::write(&dump_path, graph.to_string()).unwrap();
    assert_eq!(
        dispatch(&engine, query()).await,
        json!({"status":"unavailable"})
    );
    graph[2]["info"]["props"]["api.alsa.path"] = json!("hw:4,0");
    for shared in ["node.name", "object.serial"] {
        let mut conflict = graph[2].clone();
        conflict["id"] = json!(99);
        let other = if shared == "node.name" {
            "object.serial"
        } else {
            "node.name"
        };
        conflict["info"]["props"][other] = Value::Null;
        let mut ambiguous = graph.clone();
        ambiguous.as_array_mut().unwrap().push(conflict);
        fs::write(&dump_path, ambiguous.to_string()).unwrap();
        assert_eq!(
            dispatch(&engine, query()).await,
            json!({"status":"unavailable"}),
            "a malformed Node sharing {shared} still conflicts"
        );
    }
    graph[1]["info"]["props"]["device.serial"] = json!("Fixture_Mic_different");
    fs::write(&dump_path, graph.to_string()).unwrap();
    assert_eq!(
        dispatch(&engine, query()).await,
        json!({"status":"unavailable"})
    );
}

#[tokio::test]
async fn two_explicit_pcms_on_one_attachment_share_proof_but_implicit_dev_is_unavailable() {
    static MULTI: &[Qualification] = &[RULE, Qualification { pcm: 1, ..RULE }];
    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    for rule in MULTI {
        f.pcm(&usb, 4, "Mic4", rule, "report-52840");
    }
    symlink(&usb, f.root().join("sys/bus/usb/devices/extra-alias")).unwrap();
    let engine = f.engine_for(MULTI);
    for (selector, expected) in [
        (
            "hw:CARD=Mic4,DEV=0",
            json!({"status":"checked","proofs":[FIRST]}),
        ),
        (
            "plughw:CARD=Mic4,DEV=1",
            json!({"status":"checked","proofs":[FIRST]}),
        ),
        ("hw:CARD=Mic4", json!({"status":"unavailable"})),
        ("plughw:4", json!({"status":"unavailable"})),
    ] {
        assert_eq!(
            dispatch(&engine, request(json!({"device":selector}), verify(FIRST))).await,
            expected
        );
    }
    let unrelated = Qualification {
        family: ["0001", "0002"],
        ..RULE
    };
    let other = f.usb(2, &unrelated, "other");
    f.pcm(&other, 5, "Mic4", &unrelated, "other");
    assert_eq!(
        dispatch(
            &engine,
            request(json!({"device":"hw:CARD=Mic4,DEV=0"}), verify(FIRST))
        )
        .await,
        json!({"status":"ambiguous"}),
        "selector ambiguity is independent of report ambiguity"
    );
    assert_eq!(
        dispatch(&engine, request(json!({"device":"hw:4,0"}), verify(FIRST))).await,
        json!({"status":"checked","proofs":[FIRST]}),
        "the uniquely addressed route is unaffected"
    );
}

#[test]
fn known_stand_ins_fail_even_when_they_match_qualified_grammar() {
    for (report, prefix, accepted) in [
        ("unknown", "", false),
        ("default", "", false),
        ("01234567", "", false),
        ("123456789ABCDEF", "", false),
        ("report-00000", "report-", false),
        ("report-43789", "report-", false),
        ("Report-43789", "Report-", false),
        ("report-52840", "report-", true),
    ] {
        let rule = Qualification {
            length: report.len(),
            prefix,
            ..RULE
        };
        let db = format!("E:ID_SERIAL_SHORT={report}\n");
        assert_eq!(
            native::vetted_report(&rule, report, &db).is_some(),
            accepted,
            "{report}"
        );
    }
    assert!(native::vetted_report(&RULE, "report-52840", "E:ID_SERIAL=report-52840\n").is_none());
    assert!(
        native::vetted_report(&RULE, "report-52840", "E:ID_SERIAL_SHORT=report-39751\n").is_none()
    );
}

#[test]
fn held_real_config_monitor_and_registry_locks_do_not_block_dispatch() {
    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    f.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
    let engine = f.engine();
    let verify = || request(json!({"device":"hw:4,0"}), json!({"kind":"admit"}));
    let unavailable = json!({"status":"unavailable"});
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let check = || runtime.block_on(dispatch(&engine, verify()));
    let config = engine.cfg.lock();
    assert_eq!(check(), unavailable);
    drop(config);
    let monitor = engine.audio_monitor.lock();
    assert_eq!(check(), unavailable);
    drop(monitor);
    let shared = engine.device_registry();
    let registry = shared.lock().unwrap();
    assert_eq!(check(), unavailable);
    drop(registry);
    assert_eq!(check(), json!({"status":"checked","proofs":[FIRST]}));
}

#[tokio::test(start_paused = true)]
async fn observation_finishing_at_deadline_is_never_positive() {
    let deadline = Instant::now() + BUDGET;
    assert_eq!(
        before_deadline(
            deadline,
            async {
                tokio::time::sleep_until(deadline).await;
                Some(Verdict::Checked {
                    proofs: vec![FIRST.to_owned()],
                })
            },
            Verdict::Unavailable,
        )
        .await,
        Verdict::Unavailable
    );
}

#[tokio::test]
async fn monitor_restart_disqualifies_a_completed_snapshot_at_dispatch() {
    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    f.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
    let engine = f.engine();
    let (entered, resume) = ObservationPause::install(&engine);
    let args = request(json!({"device":"hw:4,0"}), verify(FIRST));
    let restart = async {
        entered.await.unwrap();
        engine
            .audio_monitor
            .lock()
            .start_initial(AudioBackend::Alsa)
            .unwrap();
        resume.send(()).unwrap();
    };
    let (reply, ()) = tokio::join!(dispatch(&engine, args.clone()), restart);
    assert_eq!(reply, json!({"status":"unavailable"}));
    assert_eq!(
        dispatch(&engine, args).await,
        json!({"status":"checked","proofs":[FIRST]})
    );
}

#[tokio::test(start_paused = true)]
async fn expired_dispatch_keeps_the_single_worker_fence_until_the_observer_releases_it() {
    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    f.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
    let engine = Arc::new(f.engine());
    let (entered, resume) = ObservationPause::install(&engine);
    let args = request(json!({"device":"hw:4,0"}), verify(FIRST));
    let worker_engine = Arc::clone(&engine);
    let first_args = args.clone();
    let first = tokio::spawn(async move { dispatch(&worker_engine, first_args).await });
    entered.await.unwrap();
    tokio::time::advance(BUDGET).await;
    assert_eq!(first.await.unwrap(), json!({"status":"unavailable"}));
    assert_eq!(
        dispatch(&engine, args.clone()).await,
        json!({"status":"unavailable"})
    );
    resume.send(()).unwrap();
    let observer = &engine.mic_proof.as_ref().unwrap().observer;
    drop(observer.acquire().await.unwrap());
    assert_eq!(
        dispatch(&engine, args).await,
        json!({"status":"checked","proofs":[FIRST]})
    );
}

#[tokio::test]
async fn new_engine_key_rejects_a_saved_old_proof_without_readmitting() {
    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    f.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
    let old = f.engine();
    let args = request(json!({"device":"hw:4,0"}), verify(FIRST));
    assert_eq!(
        dispatch(&old, args.clone()).await,
        json!({"status":"checked","proofs":[FIRST]})
    );
    fs::write(f.root().join("cerastream/mic-route-proof.key"), [8; 32]).unwrap();
    assert_eq!(
        dispatch(&old, args.clone()).await,
        json!({"status":"checked","proofs":[FIRST]})
    );
    let next = f.engine();
    assert_eq!(dispatch(&next, args).await, json!({"status":"mismatch"}));
}

#[test]
fn only_the_service_owned_private_key_in_a_trusted_state_directory_is_accepted() {
    let f = Fixture::new();
    let parent = File::open(f.root()).unwrap();
    let owner = rustix::process::geteuid().as_raw();
    let state = f.root().join("cerastream");
    let path = state.join("mic-route-proof.key");
    assert_eq!(key::load_key(&parent, owner), Some([7; 32]));
    assert_eq!(key::load_key(&parent, owner ^ 1), None);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(key::load_key(&parent, owner), None);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let copy = f.root().join("key-alias");
    fs::hard_link(&path, &copy).unwrap();
    assert_eq!(key::load_key(&parent, owner), None);
    fs::remove_file(&copy).unwrap();
    fs::rename(&path, &copy).unwrap();
    symlink(&copy, &path).unwrap();
    assert_eq!(key::load_key(&parent, owner), None);
    fs::remove_file(&path).unwrap();
    fs::rename(&copy, &path).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(key::load_key(&parent, owner), None);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).unwrap();
    fs::rename(&state, f.root().join("redirect")).unwrap();
    symlink(f.root().join("redirect"), &state).unwrap();
    assert_eq!(key::load_key(&parent, owner), None);
}

#[tokio::test]
async fn stock_card_roster_cannot_admit_an_unbound_explicit_pcm_to_the_mix_graph() {
    use super::super::audio_mix::{build_program_mix_with_factory, MixBuild};
    use gstreamer as gst;

    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    f.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
    let engine = f.engine();
    let registry = engine.device_registry();
    {
        let mut devices = registry.lock().unwrap();
        let now = std::time::Instant::now();
        devices.observe_added(
            DiscoveredDevice::audio("Receiver", "hw:4,0")
                .with_id("hw:CARD=Mic4")
                .with_alsa_card_id("Mic4"),
            now,
        );
        let settled = now + devices.debounce_window();
        devices.flush(settled);
    }
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let mux = gst::ElementFactory::make("mpegtsmux").build().unwrap();
    for selector in [
        "hw:CARD=Mic4,DEV=0",
        "hw:CARD=Mic4,DEV=1",
        "hw:CARD=absent,DEV=0",
    ] {
        let audio = json!({"inputs":[
            {"input_id":"embedded","tracks":[1]},
            {"input_id":"source","device":selector,"tracks":[1],"mute":true},
            {"input_id":"silent-source","tracks":[2],"silent":true}
        ]});
        let checked = if selector == "hw:CARD=Mic4,DEV=0" {
            json!({"status":"checked","proofs":[FIRST]})
        } else {
            json!({"status":"unavailable"})
        };
        assert_eq!(
            dispatch(&engine, request(audio.clone(), verify(FIRST))).await,
            checked
        );
        let audio = serde_json::from_value(audio).unwrap();
        let result = build_program_mix_with_factory(
            MixBuild {
                pipeline: &pipeline,
                mux: &mux,
                audio: &audio,
                is_network: true,
                backend: AudioBackend::Alsa,
                origin: StartOrigin::Operator,
                recovered: &std::collections::BTreeSet::new(),
            },
            &registry,
            Arc::new(|_| panic!("an unbound route must never reach source creation")),
        );
        assert!(
            matches!(result, Err(EngineError::AudioDeviceNotFound(device)) if device == selector)
        );
    }
}

#[tokio::test]
async fn later_monitor_settlement_can_enable_the_synthetic_proof_path() {
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Clone)]
    struct Delayed(Arc<AtomicBool>);
    impl audio_backend::AudioMonitorFactory for Delayed {
        fn start(
            &self,
            _: Arc<std::sync::Mutex<DeviceRegistry>>,
            _: AudioBackend,
        ) -> Result<Box<dyn audio_backend::AudioMonitorHandle>, String> {
            Ok(Box::new(self.clone()))
        }
    }
    impl audio_backend::AudioMonitorHandle for Delayed {
        fn wait_initial_enumeration(&self, _: Duration) -> bool {
            false
        }
        fn initial_enumeration_settled(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
        fn stop(&mut self) {}
    }
    let f = Fixture::new();
    let usb = f.usb(1, &RULE, "report-52840");
    f.pcm(&usb, 4, "Mic4", &RULE, "report-52840");
    let engine = f.engine();
    let settled = Arc::new(AtomicBool::new(false));
    assert!(!engine
        .install_test_audio_monitor(Arc::new(Delayed(Arc::clone(&settled))))
        .unwrap());
    let args = request(json!({"device":"hw:4,0"}), verify(FIRST));
    assert_eq!(
        dispatch(&engine, args.clone()).await,
        json!({"status":"unavailable"})
    );
    settled.store(true, Ordering::Release);
    assert_eq!(
        dispatch(&engine, args).await,
        json!({"status":"checked","proofs":[FIRST]})
    );
}
