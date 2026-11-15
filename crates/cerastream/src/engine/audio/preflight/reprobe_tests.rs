use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::reprobe::{resolve_with_reprobe, run_helper, Reprobe};
use super::*;
use cerastream_core::sources::kernel_alsa_card_id;
use cerastream_core::sources::DeviceRegistry;
use cerastream_core::sources::{DiscoveredDevice, NullSink, PipeWireNodeIdentity};
use std::path::Path;
use std::time::Instant;

const CARDS: &str = " 7 [Capture_1      ]: generic - Capture\n";
const SELECTION: &str = "hw:CARD=Capture_1";
const TARGET: &str = "alsa_input.capture";

struct Fixture {
    dir: PathBuf,
    registry: Arc<Mutex<DeviceRegistry>>,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cerastream-reprobe-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        std::fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            registry: Arc::new(Mutex::new(DeviceRegistry::with_debounce(
                Duration::ZERO,
                Arc::new(NullSink),
            ))),
        }
    }

    fn publish(registry: &Mutex<DeviceRegistry>) {
        let now = Instant::now();
        let mut registry = registry.lock().unwrap();
        registry.observe_added(
            DiscoveredDevice::audio("Capture", SELECTION).with_pipewire_node(
                PipeWireNodeIdentity {
                    node_name: Some(TARGET.into()),
                    alsa_card_id: Some("Capture_1".into()),
                    ..PipeWireNodeIdentity::default()
                },
            ),
            now,
        );
        registry.flush(now);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
    }
}

#[test]
fn a_missing_node_reprobes_the_kernel_card_once_and_resolves_its_return() {
    let fixture = Fixture::new();
    let calls = Cell::new(0);
    let runner = |_: &Path, id: &str, _: Duration| {
        assert_eq!(id, "Capture_1");
        calls.set(calls.get() + 1);
        Fixture::publish(&fixture.registry);
        Ok(())
    };
    let helper = fixture.dir.join("helper");
    let reprobe = Reprobe {
        cards: CARDS,
        helper: &helper,
        runner: &runner,
        deadline: Instant::now() + Duration::from_secs(1),
    };

    let (target, remaining) = resolve_with_reprobe(SELECTION, &fixture.registry, &reprobe).unwrap();

    assert_eq!(target, TARGET);
    assert_eq!(calls.get(), 1);
    assert!(remaining <= Duration::from_secs(1));
}

#[test]
fn kernel_card_aliases_preserve_exact_ids_before_numeric_indices() {
    let cards = " 7 [Capture_1 ]: generic - Capture\n 8 [7 ]: generic - Numeric id\n";
    for (selection, expected) in [
        ("hw:CARD=Capture_1", Some("Capture_1")),
        ("plughw:CARD=Capture_1,DEV=0", Some("Capture_1")),
        ("Capture_1", Some("Capture_1")),
        ("hw:7", Some("7")),
        ("hw:8", Some("7")),
        ("hw:CARD=missing", None),
        ("custom-source:studio", None),
    ] {
        assert_eq!(kernel_alsa_card_id(selection, cards).as_deref(), expected);
    }
}

#[test]
fn existing_nodes_absent_kernel_cards_and_unusable_helpers_never_run_the_helper() {
    for case in [
        "present",
        "absent-card",
        "missing-helper",
        "non-executable",
        "malformed",
    ] {
        let fixture = Fixture::new();
        let helper = fixture.dir.join("helper");
        match case {
            "present" => Fixture::publish(&fixture.registry),
            "missing-helper" => std::fs::remove_file(&helper).unwrap(),
            "non-executable" => {
                std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            _ => {}
        }
        let calls = Cell::new(0);
        let runner = |_: &Path, _: &str, _: Duration| {
            calls.set(calls.get() + 1);
            Ok(())
        };
        let reprobe = Reprobe {
            cards: if case == "absent-card" { "" } else { CARDS },
            helper: &helper,
            runner: &runner,
            deadline: Instant::now() + Duration::from_millis(10),
        };
        let selection = if case == "malformed" {
            "hw:CARD=../../x"
        } else {
            SELECTION
        };

        let result = resolve_with_reprobe(selection, &fixture.registry, &reprobe);

        assert_eq!(calls.get(), 0, "{case}");
        if case == "present" {
            assert_eq!(result.unwrap().0, TARGET);
        } else {
            assert!(
                matches!(
                    result,
                    Err(EngineError::ParamsInvalid(ref message))
                        if message == &format!("audio-device-unavailable: PipeWire capture device '{selection}' is busy or unavailable")
                ),
                "{case}: {result:?}"
            );
        }
    }
}

#[test]
fn helper_success_without_a_node_still_returns_the_unchanged_typed_error() {
    let fixture = Fixture::new();
    let calls = Cell::new(0);
    let runner = |_: &Path, _: &str, _: Duration| {
        calls.set(calls.get() + 1);
        Ok(())
    };
    let helper = fixture.dir.join("helper");
    let reprobe = Reprobe {
        cards: CARDS,
        helper: &helper,
        runner: &runner,
        deadline: Instant::now() + Duration::from_millis(10),
    };

    let error = resolve_with_reprobe(SELECTION, &fixture.registry, &reprobe).unwrap_err();

    assert_eq!(
        error.to_string(),
        audio_device_unavailable(AudioBackend::Pipewire, SELECTION).to_string()
    );
    assert_eq!(calls.get(), 1);
}

#[test]
fn a_registry_notification_resolves_a_node_published_by_another_thread() {
    let fixture = Fixture::new();
    let registry = Arc::clone(&fixture.registry);
    let (tx, rx) = std::sync::mpsc::channel();
    let publisher = std::thread::spawn(move || {
        rx.recv().unwrap();
        Fixture::publish(&registry);
    });
    let runner = |_: &Path, _: &str, _: Duration| {
        tx.send(()).unwrap();
        Ok(())
    };
    let helper = fixture.dir.join("helper");
    let reprobe = Reprobe {
        cards: CARDS,
        helper: &helper,
        runner: &runner,
        deadline: Instant::now() + Duration::from_secs(1),
    };

    let target = resolve_with_reprobe(SELECTION, &fixture.registry, &reprobe)
        .unwrap()
        .0;

    publisher.join().unwrap();
    assert_eq!(target, TARGET);
}

#[test]
fn a_failed_helper_does_not_claim_a_successful_resolution() {
    let fixture = Fixture::new();
    let runner = |_: &Path, _: &str, _: Duration| Err(std::io::Error::other("refused"));
    let helper = fixture.dir.join("helper");
    let reprobe = Reprobe {
        cards: CARDS,
        helper: &helper,
        runner: &runner,
        deadline: Instant::now() + Duration::from_secs(1),
    };

    let result = resolve_with_reprobe(SELECTION, &fixture.registry, &reprobe);

    assert!(matches!(result, Err(EngineError::ParamsInvalid(_))));
}

#[test]
fn the_real_command_runner_bounds_a_hung_helper_and_ignores_success_text() {
    let fixture = Fixture::new();
    let helper = fixture.dir.join("helper");
    for (script, budget) in [
        (
            "#!/bin/sh\nexec tail -f /dev/null\n",
            Duration::from_millis(10),
        ),
        (
            "#!/bin/sh\nexec tail -f /dev/null\n",
            Duration::from_nanos(1),
        ),
        (
            "#!/bin/sh\necho success\nexit 1\n",
            Duration::from_millis(10),
        ),
    ] {
        std::fs::write(&helper, script).unwrap();

        let result = run_helper(&helper, "Capture_1", budget);

        assert!(result.is_err());
    }
}
