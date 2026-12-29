use std::sync::mpsc;

use super::*;
use crate::engine::audio_meter::AudioMeter;
use cerastream_core::sources::NullSink;

#[derive(Default)]
struct Handle {
    startup: Option<mpsc::Receiver<()>>,
    release: Option<mpsc::Receiver<()>>,
}

impl AudioMonitorHandle for Handle {
    fn initialize_until(&mut self, deadline: Instant) -> Result<(), String> {
        if let Some(startup) = self.startup.take() {
            startup
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| "stalled initialization".to_string())?;
        }
        Ok(())
    }

    fn wait_initial_enumeration(&self, _: Duration) -> bool {
        true
    }

    fn stop(&mut self) {
        panic!("release must use the shared deadline");
    }

    fn stop_until(&mut self, deadline: Instant) -> Result<(), mpsc::RecvTimeoutError> {
        if let Some(release) = &self.release {
            release.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Factory {
    next: Mutex<Handle>,
    starts: Mutex<Vec<AudioBackend>>,
}

impl AudioMonitorFactory for Factory {
    fn start(
        &self,
        _: Arc<std::sync::Mutex<DeviceRegistry>>,
        backend: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String> {
        self.starts.lock().push(backend);
        Ok(Box::new(std::mem::take(&mut *self.next.lock())))
    }
}

#[test]
fn stalled_old_release_or_new_initialization_fences_replacement_until_release() {
    use AudioBackend::{Alsa, Pipewire};
    for stall_old in [true, false] {
        let registry = Arc::new(std::sync::Mutex::new(DeviceRegistry::with_debounce(
            Duration::ZERO,
            Arc::new(NullSink),
        )));
        let factory = Arc::new(Factory::default());
        let monitor = Mutex::new(AudioMonitorController::new(registry, factory.clone()));
        let meter = Mutex::new(AudioMeter::with_backend(Alsa));
        let (release, held) = mpsc::channel();
        let (resume, startup) = mpsc::channel();
        let handle = Handle {
            startup: (!stall_old).then_some(startup),
            release: Some(held),
        };
        if stall_old {
            *factory.next.lock() = handle;
            monitor.lock().start_initial(Alsa).unwrap();
        } else {
            monitor.lock().start_initial(Alsa).unwrap();
            *factory.next.lock() = handle;
        }

        let deadline = Instant::now() + Duration::from_millis(20);
        let error = apply_until(&monitor, &meter, Pipewire, deadline).unwrap_err();
        assert!(error.to_string().contains("release unconfirmed"));
        assert_eq!(monitor.lock().observed_generation(), None);
        assert_eq!(monitor.lock().active_backend(), None);
        assert_eq!(meter.lock().configured_backend(), Alsa);
        assert!(resume.send(()).is_err(), "expired startup was still armed");
        let mut expected = vec![Alsa];
        if !stall_old {
            expected.push(Pipewire);
        }
        assert_eq!(*factory.starts.lock(), expected, "no overlapping fallback");

        release.send(()).unwrap();
        apply_audio_backend(&monitor, &meter, Alsa).unwrap();
        expected.push(Alsa);
        assert_eq!(*factory.starts.lock(), expected);
        assert_eq!(monitor.lock().active_backend(), Some(Alsa));
        assert_eq!(meter.lock().configured_backend(), Alsa);
    }
}

#[test]
fn busy_meter_cannot_leave_a_failed_replacement_active() {
    use AudioBackend::{Alsa, Pipewire};
    let registry = DeviceRegistry::new(Arc::new(NullSink));
    let registry = Arc::new(std::sync::Mutex::new(registry));
    let factory = Arc::new(Factory::default());
    let monitor = Mutex::new(AudioMonitorController::new(registry, factory));
    let meter = Mutex::new(AudioMeter::with_backend(Alsa));
    monitor.lock().start_initial(Alsa).unwrap();
    let held = meter.lock();
    let deadline = Instant::now() + Duration::from_millis(20);
    let error = apply_until(&monitor, &meter, Pipewire, deadline).unwrap_err();
    assert!(error.to_string().contains("meter busy"));
    assert_eq!(held.configured_backend(), Alsa);
    assert_eq!(monitor.lock().active_backend(), None);
    drop(held);
    apply_audio_backend(&monitor, &meter, Alsa).unwrap();
    assert_eq!(monitor.lock().active_backend(), Some(Alsa));
}
