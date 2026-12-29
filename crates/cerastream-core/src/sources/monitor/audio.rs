//! A single native owner across audio backend changes. Only an initialized
//! request has registry access; between requests only discovery stays alive.

use super::{
    build_monitor, run_loop, AudioBackend, DeviceMonitor, DeviceRegistry, DiscoveredDevice,
    MonitorConfig, MonitorRequest, NativeMonitor, INITIAL_ENUMERATION_BOUND,
};
use crate::sources::pw_registry;
use gstreamer::{self as gst, prelude::*};
use serde_json::Value;
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// Serializes this engine's monitor requests and owns final native release.
#[derive(Default)]
pub struct AudioDiscovery(Mutex<Option<Worker>>);

struct Worker {
    requests: mpsc::SyncSender<MonitorRequest>,
    finished: mpsc::Receiver<()>,
}

impl AudioDiscovery {
    /// Start a fresh audio monitor after the previous request has released its registry.
    ///
    /// # Errors
    /// Returns an error if the native worker cannot accept a request.
    pub fn spawn(
        &self,
        registry: Arc<Mutex<DeviceRegistry>>,
        backend: AudioBackend,
    ) -> Result<DeviceMonitor, String> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let worker = match slot.as_ref() {
            Some(worker) => worker,
            None => slot.insert(Worker::spawn()?),
        };
        let (handle, request) = DeviceMonitor::request(
            registry,
            MonitorConfig {
                video: false,
                audio_backend: backend,
                ..MonitorConfig::default()
            },
        );
        worker
            .requests
            .try_send(request)
            .map_err(|e| format!("submit audio monitor: {e}"))?;
        Ok(handle)
    }
}

impl Drop for AudioDiscovery {
    fn drop(&mut self) {
        let slot = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(worker) = slot.take() {
            drop(worker.requests);
            if let Err(error) = worker.finished.recv_timeout(INITIAL_ENUMERATION_BOUND) {
                crate::jlog!(Error, "audio discovery release unconfirmed: {error}");
            }
        }
    }
}

impl Worker {
    fn spawn() -> Result<Self, String> {
        let (requests, incoming) = mpsc::sync_channel::<MonitorRequest>(1);
        let (done, finished) = mpsc::channel();
        thread::Builder::new()
            .name("cerastream-devmon".into())
            .spawn(move || {
                let mut retained = None;
                while let Ok(request) = incoming.recv() {
                    let previous = retained.take();
                    request.run(
                        |config| AudioMonitor::start(config, previous),
                        |audio, registry, sink, config, stop, initial| {
                            run_loop(&audio.monitor, registry, sink, config, stop, initial);
                        },
                        |audio| {
                            retained = audio
                                .retained
                                .or_else(|| audio.cookie.and_then(StartedProvider::pipewire));
                            audio.monitor.native.stop();
                        },
                    );
                }
                drop(retained);
                let _ = done.send(());
            })
            .map_err(|e| format!("spawn audio monitor: {e}"))?;
        Ok(Self { requests, finished })
    }
}

struct StartedProvider {
    native: gst::DeviceProvider,
    cookie: u64,
}

impl StartedProvider {
    fn pipewire(cookie: u64) -> Option<Self> {
        let native = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider")?;
        if !native.is_started() || native.devices().is_empty() {
            return None;
        }
        native.start().ok()?;
        Some(Self { native, cookie })
    }
}

impl Drop for StartedProvider {
    fn drop(&mut self) {
        self.native.stop();
    }
}

struct AudioMonitor {
    monitor: NativeMonitor,
    cookie: Option<u64>,
    retained: Option<StartedProvider>,
}

impl AudioMonitor {
    fn start(config: &MonitorConfig, previous: Option<StartedProvider>) -> Result<Self, String> {
        let cookie = Snapshot::read().map(|snapshot| snapshot.cookie);
        // Release a dead core BEFORE start. A new monitor can start its
        // providers asynchronously, so never trade away a healthy start.
        let retained = previous.filter(|provider| Some(provider.cookie) == cookie);
        let mut monitor = build_monitor(config)?;
        if retained.is_some() {
            // Subscribe before taking the snapshot. Later additions arrive on
            // the new monitor bus, even if they missed this seed.
            let Some(live) = Snapshot::read().filter(|live| Some(live.cookie) == cookie) else {
                monitor.native.stop();
                return Err("PipeWire daemon changed or unavailable during handoff".into());
            };
            monitor.live = Some(live);
        }
        Ok(Self {
            monitor,
            cookie,
            retained,
        })
    }
}

pub(super) struct Snapshot {
    cookie: u64,
    nodes: Vec<(String, Option<String>)>,
}

impl Snapshot {
    fn read() -> Option<Self> {
        let socket = pw_registry::service_socket()?;
        let bytes = pw_registry::dump(&socket, Duration::from_millis(400))?;
        Self::parse(&bytes)
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let rows: Vec<Value> = serde_json::from_slice(bytes).ok()?;
        let mut cores = rows
            .iter()
            .filter(|row| row["type"] == "PipeWire:Interface:Core" && row["id"] == 0);
        let cookie = cores.next()?["info"]["cookie"].as_u64()?;
        if cores.next().is_some() {
            return None;
        }
        let nodes = rows
            .iter()
            .filter(|row| row["type"] == "PipeWire:Interface:Node")
            .filter_map(|row| {
                let props = &row["info"]["props"];
                let serial = props["object.serial"].as_u64()?.to_string();
                Some((serial, props["node.name"].as_str().map(str::to_owned)))
            })
            .collect();
        Some(Self { cookie, nodes })
    }

    pub(super) fn contains(&self, device: &DiscoveredDevice) -> bool {
        // A default change can replace the GstDevice in the provider list
        // without changing the pointer used by the eventual removal.
        device.pipewire_node.as_ref().is_none_or(|node| {
            self.nodes.iter().any(|(serial, name)| {
                node.object_serial.as_ref() == Some(serial) && node.node_name == *name
            })
        })
    }
}
