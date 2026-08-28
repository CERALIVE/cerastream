//! Task 23 evidence generator. `cargo run --example sources_evidence -- <scenario>`
//! where `<scenario>` is `hotplug` or `yank`.
//!
//! `hotplug` prints (1) a real `GstDeviceMonitor` enumeration of the host's
//! capture devices — proving `show_all_devices(true)` discovery, path de-dup, and
//! caps probing end-to-end — and (2) the registry's debounced add/remove state
//! machine driven through a full cycle. `yank` drives the "selected device pulled"
//! path and shows the typed `SourceLost` with no panic. The v4l2loopback round
//! trip itself is covered by `tests/sources_hotplug.rs` (root-gated).

#[cfg(feature = "gst")]
fn main() {
    let scenario = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "hotplug".to_string());
    match scenario.as_str() {
        "hotplug" => imp::hotplug(),
        "yank" => imp::yank(),
        other => {
            eprintln!("unknown scenario {other:?}; use `hotplug` or `yank`");
            std::process::exit(2);
        }
    }
}

#[cfg(not(feature = "gst"))]
fn main() {
    eprintln!("sources_evidence requires the `gst` feature");
}

#[cfg(feature = "gst")]
mod imp {
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use cerastream_core::sources::{
        DeviceEvent, DeviceMonitor, DeviceRegistry, DiscoveredDevice, MonitorConfig,
    };
    use gstreamer as gst;

    const DB: Duration = Duration::from_millis(100);

    fn ids(r: &DeviceRegistry) -> Vec<String> {
        r.list().iter().map(|d| d.id.clone()).collect()
    }

    fn drain(rx: &Receiver<DeviceEvent>) -> Vec<DeviceEvent> {
        rx.try_iter().collect()
    }

    pub fn hotplug() {
        let _ = gst::init();
        println!("== Task 23 — hotplug cycle evidence ==");
        println!("gstreamer: {}", gst::version_string());

        real_enumeration();
        simulated_cycle();
    }

    fn real_enumeration() {
        println!(
            "\n-- real GstDeviceMonitor enumeration (set_show_all_devices(true), dedup by path) --"
        );
        let (tx, _rx) = mpsc::channel::<DeviceEvent>();
        let registry = Arc::new(Mutex::new(DeviceRegistry::with_debounce(
            Duration::from_millis(150),
            Arc::new(tx),
        )));
        match DeviceMonitor::start(Arc::clone(&registry), MonitorConfig::default()) {
            Ok(monitor) => {
                std::thread::sleep(Duration::from_millis(900));
                let reg = registry
                    .lock()
                    .expect("device registry mutex is not poisoned during evidence collection");
                println!("discovered {} device(s):", reg.len());
                for d in reg.list() {
                    println!(
                        "  [{}] id={} name={:?}",
                        d.kind.as_str(),
                        d.id,
                        d.display_name
                    );
                    println!("        path={:?} serial={:?}", d.path, d.serial);
                    println!("        caps: {}", d.caps_summary.digest());
                    let h = &d.platform_hints;
                    println!(
                        "        hints: api={:?} driver={:?} bus={:?}",
                        h.api, h.driver, h.bus
                    );
                }
                drop(reg);
                drop(monitor);
            }
            Err(e) => println!("(device monitor unavailable in this environment: {e})"),
        }
    }

    fn simulated_cycle() {
        println!("\n-- registry hotplug state machine (debounce=100ms, mocked bus) --");
        let (tx, rx) = mpsc::channel::<DeviceEvent>();
        let mut r = DeviceRegistry::with_debounce(DB, Arc::new(tx));
        let t0 = Instant::now();

        let cam = DiscoveredDevice::video("QA-Cam", "/dev/video33");
        r.observe_added(cam, t0);
        let n = r.flush(t0 + DB);
        report("add /dev/video33", n, &drain(&rx), &ids(&r));

        // Burst add/remove/add of a second device, entirely inside the window.
        let flaky = DiscoveredDevice::video("Flaky", "/dev/video34");
        let t1 = t0 + DB;
        r.observe_added(flaky.clone(), t1);
        r.observe_removed("/dev/video34", t1 + Duration::from_millis(5));
        r.observe_added(flaky, t1 + Duration::from_millis(10));
        let mid = r.flush(t1 + Duration::from_millis(12));
        let n = r.flush(t1 + Duration::from_millis(10) + DB);
        println!(
            "  burst add/remove/add: mid-burst commits={mid}, net commits={n} (debounced to one add)"
        );
        report("after burst", 0, &drain(&rx), &ids(&r));

        // Remove the first device.
        let t2 = t1 + Duration::from_millis(10) + DB;
        r.observe_removed("/dev/video33", t2);
        let n = r.flush(t2 + DB);
        report("remove /dev/video33", n, &drain(&rx), &ids(&r));
    }

    pub fn yank() {
        println!("== Task 23 — device yank (selected source) evidence ==");
        let (tx, rx) = mpsc::channel::<DeviceEvent>();
        let mut r = DeviceRegistry::with_debounce(DB, Arc::new(tx));
        let t0 = Instant::now();

        r.observe_added(DiscoveredDevice::video("QA-Cam", "/dev/video33"), t0);
        r.flush(t0 + DB);
        let _ = drain(&rx);
        println!("committed: {:?}", ids(&r));

        let selected = r.select("/dev/video33");
        println!(
            "select(/dev/video33) = {selected}; selected = {:?}",
            r.selected()
        );

        let t1 = t0 + DB;
        r.observe_removed("/dev/video33", t1);
        let n = r.flush(t1 + DB);
        let events = drain(&rx);
        println!("\nyank → flush emitted {n} event(s):");
        for e in &events {
            println!("  {} -> {}", e.tag(), e.device().id);
        }
        println!(
            "selection now {:?}; list {:?}; process intact (no panic)",
            r.selected(),
            ids(&r)
        );

        assert!(
            events.iter().any(|e| e.tag() == "source-lost"),
            "yank of selected device must emit SourceLost"
        );
        assert!(r.selected().is_none(), "selection cleared on loss");
    }

    fn report(label: &str, commits: usize, events: &[DeviceEvent], list: &[String]) {
        if commits > 0 {
            println!("  {label}: {commits} commit(s)");
        }
        for e in events {
            println!("    event: {} -> {}", e.tag(), e.device().id);
        }
        println!("    list: {list:?}");
    }
}
