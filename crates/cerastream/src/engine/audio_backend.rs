//! Effective audio-backend selection and restartable device-monitor ownership.

use std::sync::{mpsc::RecvTimeoutError, Arc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::oneshot;

use cerastream_core::config::AudioBackend;
use cerastream_core::sources::{
    DeviceMonitor, DeviceRegistry, MonitorConfig, INITIAL_ENUMERATION_BOUND,
};
use cerastream_ipc::error::EngineError;
use cerastream_ipc::messages::{AudioBackendWire, AudioConfig};

#[cfg(test)]
mod tests;

pub(crate) trait AudioMonitorHandle: Send {
    fn initialize_until(&mut self, _deadline: Instant) -> Result<(), String> {
        Ok(())
    }
    fn wait_initial_enumeration(&self, bound: Duration) -> bool;
    fn initial_enumeration_settled(&self) -> bool {
        false
    }
    fn stop(&mut self);
    fn stop_until(&mut self, _deadline: Instant) -> Result<(), RecvTimeoutError> {
        self.stop();
        Ok(())
    }
}

impl AudioMonitorHandle for DeviceMonitor {
    fn initialize_until(&mut self, deadline: Instant) -> Result<(), String> {
        Self::initialize_until(self, deadline)
    }

    fn wait_initial_enumeration(&self, bound: Duration) -> bool {
        Self::wait_initial_enumeration(self, bound)
    }

    fn initial_enumeration_settled(&self) -> bool {
        Self::initial_enumeration_settled(self)
    }

    fn stop(&mut self) {
        Self::stop(self);
    }

    fn stop_until(&mut self, deadline: Instant) -> Result<(), RecvTimeoutError> {
        Self::stop_until(self, deadline)
    }
}

pub(crate) trait AudioMonitorFactory: Send + Sync {
    fn start(
        &self,
        registry: Arc<std::sync::Mutex<DeviceRegistry>>,
        backend: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String>;
}

struct GstAudioMonitorFactory;

impl AudioMonitorFactory for GstAudioMonitorFactory {
    fn start(
        &self,
        registry: Arc<std::sync::Mutex<DeviceRegistry>>,
        backend: AudioBackend,
    ) -> Result<Box<dyn AudioMonitorHandle>, String> {
        DeviceMonitor::spawn(
            registry,
            MonitorConfig {
                audio_backend: backend,
                video: false,
                ..MonitorConfig::default()
            },
        )
        .map(|monitor| Box::new(monitor) as Box<dyn AudioMonitorHandle>)
    }
}

struct RunningMonitor {
    backend: AudioBackend,
    handle: Box<dyn AudioMonitorHandle>,
    enumerated: bool,
}

pub(crate) struct AudioMonitorController {
    registry: Arc<std::sync::Mutex<DeviceRegistry>>,
    factory: Arc<dyn AudioMonitorFactory>,
    running: Option<RunningMonitor>,
    retiring: Option<Box<dyn AudioMonitorHandle>>,
    initialized: bool,
    generation: u64,
}

impl AudioMonitorController {
    pub(crate) fn production(registry: Arc<std::sync::Mutex<DeviceRegistry>>) -> Self {
        Self::new(registry, Arc::new(GstAudioMonitorFactory))
    }

    pub(crate) fn new(
        registry: Arc<std::sync::Mutex<DeviceRegistry>>,
        factory: Arc<dyn AudioMonitorFactory>,
    ) -> Self {
        Self {
            registry,
            factory,
            running: None,
            retiring: None,
            initialized: false,
            generation: 0,
        }
    }

    pub(crate) fn start_initial(&mut self, backend: AudioBackend) -> Result<bool, String> {
        self.initialized = true;
        let mut deadline = Instant::now() + INITIAL_ENUMERATION_BOUND;
        self.restart(backend, &mut deadline, &mut None)
    }

    #[cfg(test)]
    pub(crate) fn apply(&mut self, backend: AudioBackend) -> Result<bool, String> {
        let mut deadline = Instant::now() + INITIAL_ENUMERATION_BOUND;
        self.apply_until(backend, &mut deadline, &mut None)
    }

    fn apply_until(
        &mut self,
        backend: AudioBackend,
        deadline: &mut Instant,
        overdue: &mut Option<oneshot::Sender<()>>,
    ) -> Result<bool, String> {
        if Instant::now() >= *deadline {
            return Err("device-monitor deadline expired".into());
        }
        if !self.initialized || self.active_backend() == Some(backend) {
            return Ok(true);
        }
        self.restart(backend, deadline, overdue)
    }

    fn restart(
        &mut self,
        backend: AudioBackend,
        deadline: &mut Instant,
        overdue: &mut Option<oneshot::Sender<()>>,
    ) -> Result<bool, String> {
        self.generation = self.generation.wrapping_add(1);
        let previous_backend = self.active_backend();
        let mut release = self.finish_release(*deadline);
        if release == Err(RecvTimeoutError::Timeout) && overdue.is_some() {
            // Only the retirement slot owns work beyond its deadline. Resume
            // the same receipt, never a failed open or a disconnected worker.
            notify_overdue(overdue);
            while release == Err(RecvTimeoutError::Timeout) {
                release = self.finish_release(Instant::now() + INITIAL_ENUMERATION_BOUND);
            }
            *deadline = Instant::now() + INITIAL_ENUMERATION_BOUND;
        }
        release.map_err(|error| format!("device-monitor release unconfirmed: {error}"))?;
        let deadline = *deadline;
        let result = self.install(backend, deadline);
        if result.is_err() && self.retiring.is_none() && Instant::now() < deadline {
            if let Some(previous) = previous_backend {
                let _ = self.install(previous, deadline);
            }
        }
        result
    }

    // Never clear or reseed through a worker that may still be in a native probe.
    fn finish_release(&mut self, deadline: Instant) -> Result<(), RecvTimeoutError> {
        if let Some(running) = self.running.take() {
            self.retiring = Some(running.handle);
        }
        if let Some(handle) = &mut self.retiring {
            handle.stop_until(deadline)?;
            self.retiring = None;
        }
        Ok(())
    }

    fn install(&mut self, backend: AudioBackend, deadline: Instant) -> Result<bool, String> {
        DeviceRegistry::clear_shared_audio(&self.registry);
        if Instant::now() >= deadline {
            return Err("device-monitor deadline expired".into());
        }
        let mut handle = self.factory.start(Arc::clone(&self.registry), backend)?;
        if let Err(error) = handle.initialize_until(deadline) {
            self.retiring = Some(handle);
            if let Err(release) = self.finish_release(deadline) {
                return Err(format!(
                    "{error}; device-monitor release unconfirmed: {release}"
                ));
            }
            return Err(error);
        }
        let enumerated =
            handle.wait_initial_enumeration(deadline.saturating_duration_since(Instant::now()));
        self.running = Some(RunningMonitor {
            backend,
            handle,
            enumerated,
        });
        Ok(enumerated)
    }

    pub(crate) fn active_backend(&self) -> Option<AudioBackend> {
        self.running.as_ref().map(|running| running.backend)
    }

    pub(super) fn observed_generation(&self) -> Option<(AudioBackend, u64)> {
        let running = self.running.as_ref()?;
        (running.enumerated || running.handle.initial_enumeration_settled())
            .then_some((running.backend, self.generation))
    }
}

pub(crate) const fn backend_from_wire(backend: AudioBackendWire) -> AudioBackend {
    match backend {
        AudioBackendWire::Alsa => AudioBackend::Alsa,
        AudioBackendWire::Pipewire => AudioBackend::Pipewire,
    }
}

pub(crate) const fn backend_to_wire(backend: AudioBackend) -> AudioBackendWire {
    match backend {
        AudioBackend::Alsa => AudioBackendWire::Alsa,
        AudioBackend::Pipewire => AudioBackendWire::Pipewire,
    }
}

pub(crate) fn effective_audio_backend(
    persisted: AudioBackend,
    audio: Option<&AudioConfig>,
) -> AudioBackend {
    audio
        .and_then(|config| config.backend)
        .map_or(persisted, backend_from_wire)
}

impl super::Engine {
    pub(crate) fn start_device_monitor(&self) -> Result<bool, String> {
        let backend = self.cfg.lock().audio.backend;
        self.audio_monitor.lock().start_initial(backend)
    }

    pub(super) async fn prepare_audio_backend(
        &self,
        audio: Option<&AudioConfig>,
        bound: Option<AudioBackend>,
    ) -> Result<AudioBackend, EngineError> {
        let backend =
            bound.unwrap_or_else(|| effective_audio_backend(self.cfg.lock().audio.backend, audio));
        let monitor = Arc::clone(&self.audio_monitor);
        let meter = Arc::clone(&self.audio_meter);
        let deadline = Instant::now() + INITIAL_ENUMERATION_BOUND;
        let rollback = self.inner.lock().rebuild.rollback_until;
        let deadline = rollback.map_or(deadline, |until| until.min(deadline));
        // Keep matching control requests while the old monitor stops and the
        // replacement lists devices. The launch still owns the lifecycle turn.
        let result =
            tokio::task::spawn_blocking(move || apply_until(&monitor, &meter, backend, deadline))
                .await
                .map_err(|error| EngineError::Internal(format!("audio monitor worker: {error}")))?;
        if rollback.is_some_and(|until| Instant::now() >= until) {
            return Err(EngineError::StartCancelled);
        }
        result?;
        Ok(backend)
    }

    /// Off the caller's worker: the monitor's native reconfigure can wait up to
    /// `INITIAL_ENUMERATION_BOUND`, and the meter after it.
    pub(crate) fn apply_audio_backend(&self, backend: AudioBackend) -> Result<(), EngineError> {
        #[cfg(test)]
        super::meter_bridge::seam::entering(&self.audio_meter);
        super::meter_bridge::off_worker(|| {
            apply_audio_backend(&self.audio_monitor, &self.audio_meter, backend)
        })
    }

    #[cfg(test)]
    pub(crate) fn install_test_audio_monitor(
        &self,
        factory: Arc<dyn AudioMonitorFactory>,
    ) -> Result<bool, String> {
        let backend = self.cfg.lock().audio.backend;
        let mut controller = AudioMonitorController::new(self.device_registry(), factory);
        let enumerated = controller.start_initial(backend)?;
        *self.audio_monitor.lock() = controller;
        Ok(enumerated)
    }

    #[cfg(test)]
    pub(crate) fn monitor_backend(&self) -> Option<AudioBackend> {
        self.audio_monitor.lock().active_backend()
    }
}

pub(crate) type SharedAudioMonitorController = Arc<Mutex<AudioMonitorController>>;

pub(super) fn apply_audio_backend(
    monitor: &Mutex<AudioMonitorController>,
    meter: &Mutex<super::audio_meter::AudioMeter>,
    backend: AudioBackend,
) -> Result<(), EngineError> {
    apply_until(
        monitor,
        meter,
        backend,
        Instant::now() + INITIAL_ENUMERATION_BOUND,
    )
}

fn apply_until(
    monitor: &Mutex<AudioMonitorController>,
    meter: &Mutex<super::audio_meter::AudioMeter>,
    backend: AudioBackend,
    deadline: Instant,
) -> Result<(), EngineError> {
    apply_with_owner(monitor, meter, backend, deadline, None)
}

fn notify_overdue(overdue: &mut Option<oneshot::Sender<()>>) {
    if let Some(signal) = overdue.take() {
        let _ = signal.send(());
    }
}

pub(super) fn apply_with_owner(
    monitor: &Mutex<AudioMonitorController>,
    meter: &Mutex<super::audio_meter::AudioMeter>,
    backend: AudioBackend,
    mut deadline: Instant,
    mut overdue: Option<oneshot::Sender<()>>,
) -> Result<(), EngineError> {
    // Keep backend changes serialized through the meter commit, but never
    // hold the meter during native startup or teardown.
    let remaining = deadline.saturating_duration_since(Instant::now());
    let mut controller = monitor.try_lock_for(remaining).ok_or_else(|| {
        EngineError::Internal("device monitor reconfigure: controller busy".into())
    })?;
    let previous = controller.active_backend();
    let owned = overdue.is_some();
    let enumerated = controller
        .apply_until(backend, &mut deadline, &mut overdue)
        .map_err(|error| EngineError::Internal(format!("device monitor reconfigure: {error}")))?;
    if !enumerated {
        cerastream_core::jlog!(Info,
            "device enumeration did not settle within {} ms after audio backend changed to {backend}",
            INITIAL_ENUMERATION_BOUND.as_millis()
        );
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let mut meter = match meter.try_lock_for(remaining) {
        Some(meter) => meter,
        // The slot's native job still owns this commit even if release
        // already consumed its one overdue notification.
        None if owned => {
            notify_overdue(&mut overdue);
            meter.lock()
        }
        None => {
            if previous != controller.active_backend()
                && controller.finish_release(deadline).is_ok()
            {
                DeviceRegistry::clear_shared_audio(&controller.registry);
            }
            return Err(EngineError::Internal(
                "audio meter reconfigure: meter busy".into(),
            ));
        }
    };
    meter.reconfigure_backend(backend);
    Ok(())
}
