//! The runtime capture binding shared by the program probe and actual sources.

use std::sync::{Arc, Mutex};

use cerastream_core::config::AudioBackend;
use cerastream_core::sources::DeviceRegistry;
use cerastream_ipc::error::EngineError;
use gst::prelude::*;
use gstreamer as gst;
use tokio::time::Instant;

use super::super::audio::{
    audio_device_unavailable, probe_verified_audio, program_audio_source_spec,
    realize_audio_source, AudioSourceFactory, ResolvedAudioDevice,
};
use super::super::capture_resilience::StartOrigin;
#[cfg(test)]
use super::pipewire;
use super::{
    alsa, native, route_proof, unavailable, BoundRoute, CaptureRelease, Observed, ProofState,
    BUDGET, VERIFIED_PROBE_MAX,
};

/// A fresh observation carried by the lifecycle owner to the program graph.
pub(in crate::engine) struct BoundAudio {
    local: Option<Arc<LocalRoutes>>,
    release: Arc<CaptureRelease>,
}

struct LocalRoutes {
    state: Arc<ProofState>,
    roster: Arc<Mutex<DeviceRegistry>>,
    backend: AudioBackend,
    observed: Observed,
}

impl std::fmt::Debug for BoundAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundAudio")
            .field("backend", &self.backend())
            .finish_non_exhaustive()
    }
}

impl BoundAudio {
    pub(super) fn new(
        state: Arc<ProofState>,
        roster: Arc<Mutex<DeviceRegistry>>,
        backend: AudioBackend,
        observed: Observed,
    ) -> Self {
        Self {
            local: Some(Arc::new(LocalRoutes {
                state,
                roster,
                backend,
                observed,
            })),
            release: Arc::default(),
        }
    }

    pub(in crate::engine) fn no_local() -> Self {
        Self {
            local: None,
            release: Arc::default(),
        }
    }

    pub(in crate::engine) fn backend(&self) -> Option<AudioBackend> {
        self.local.as_ref().map(|local| local.backend)
    }

    pub(in crate::engine) fn capture_owner(&self) -> Option<Arc<CaptureRelease>> {
        self.capture_release().map(Arc::clone)
    }

    pub(in crate::engine) fn capture_release(&self) -> Option<&Arc<CaptureRelease>> {
        self.local.as_ref().map(|_| &self.release)
    }

    pub(in crate::engine) fn for_graph(
        &self,
        until: std::time::Instant,
        cancel: Option<Arc<cerastream_transport::ReconnectCancel>>,
    ) -> Arc<Self> {
        let release = CaptureRelease::building(until, cancel);
        #[cfg(test)]
        let release = {
            let mut release = release;
            if let Some(local) = &self.local {
                release.timing = local.state.timing.clone();
                release.close_wait = local.state.close_wait;
                release.timing.note("begin graph build");
            }
            release
        };
        Arc::new(Self {
            local: self.local.clone(),
            release: Arc::new(release),
        })
    }

    pub(in crate::engine) fn contains(&self, key: &str) -> bool {
        self.local.as_ref().is_some_and(|local| {
            local
                .observed
                .routes
                .iter()
                .any(|route| route.selection == key)
        })
    }

    pub(in crate::engine) fn source(
        &self,
        backend: AudioBackend,
        key: &str,
        origin: StartOrigin,
        defer: bool,
        safety: &super::super::audio::AudioSafety,
    ) -> Result<(ResolvedAudioDevice, Arc<AudioSourceFactory>, bool), EngineError> {
        let local = self.local.as_ref().ok_or_else(unavailable)?;
        let (route, proof) = local
            .observed
            .routes
            .iter()
            .zip(&local.observed.proofs)
            .find(|(route, _)| route.selection == key && local.backend == backend)
            .ok_or_else(unavailable)?;
        let route = route.clone();
        let proof = proof.clone();
        let state = Arc::clone(&local.state);
        let release = Arc::clone(&self.release);
        let target = target_for(&route);
        // A different selection can resolve to the same held PCM or node.
        safety.admit_device(backend, key, &target)?;
        let resolved = ResolvedAudioDevice::verified(
            backend,
            key,
            target.clone(),
            route.pipewire.as_ref().map(|node| node.name().to_owned()),
            Arc::clone(&release),
        );
        let checked = resolved.clone();
        let roster = Arc::clone(&local.roster);
        let spec = program_audio_source_spec(backend, &target);
        let spec = if route.pipewire.is_some() {
            let mut spec = spec;
            spec.props.retain(|(key, _)| key != "stream-properties");
            spec.prop(
                "stream-properties",
                "props,node.group=(string)pipewire.dummy,node.dont-fallback=(string)true,node.dont-move=(string)true,node.dont-reconnect=(string)true",
            )
        } else {
            spec
        };
        let factory: Arc<AudioSourceFactory> = Arc::new(move |_| {
            release.admit()?;
            let deadline = Instant::from_std(release.deadline(BUDGET));
            if Instant::now() >= deadline
                || !release.can_open()
                || !checked.roster_is_current(&roster)
            {
                #[cfg(test)]
                state
                    .timing
                    .note("open refused: deadline, release or roster");
                return Err(unavailable());
            }
            #[cfg(test)]
            let synthetic = state.synthetic_source.lock().clone();
            #[cfg(test)]
            if let Some(source) = synthetic {
                if !route.current(&state, &proof) {
                    state.timing.note("native route revalidation refused");
                    return Err(unavailable());
                }
                if let Some(node) = &route.pipewire {
                    let socket = state.pipewire_socket().ok_or_else(unavailable)?;
                    let registry = pipewire::Registry::read(&state.root, &socket, deadline)
                        .ok_or_else(unavailable)?;
                    if !node.is_current(&registry) {
                        return Err(unavailable());
                    }
                }
                state.timing.note("open synthetic source");
                let source = source(&spec)?;
                release.retain(&source);
                return match release.transition(
                    &source,
                    deadline.saturating_duration_since(Instant::now()),
                    |source| source.set_state(gst::State::Ready).is_ok(),
                ) {
                    Some(true) => {
                        state.timing.note("source READY");
                        Ok(source)
                    }
                    Some(false) => {
                        state.timing.note("source READY refused");
                        release.close(&source);
                        Err(unavailable())
                    }
                    None => {
                        state.timing.note("source READY missing receipt");
                        Err(unavailable())
                    }
                };
            }
            let source = realize_audio_source(&spec)?;
            release.retain(&source);
            let (route, proof, state) = (route.clone(), proof.clone(), Arc::clone(&state));
            let (chosen, roster) = (checked.clone(), Arc::clone(&roster));
            let ready = release.transition(
                &source,
                deadline.saturating_duration_since(Instant::now()),
                move |source| {
                    if !route.current(&state, &proof) || Instant::now() >= deadline {
                        return Err(unavailable());
                    }
                    if let Some(node) = &route.pipewire {
                        let socket = state.pipewire_socket().ok_or_else(unavailable)?;
                        node.ready(source, &socket, deadline)
                            .ok_or_else(unavailable)?;
                    } else {
                        alsa::configure(source, route.native.card, route.native.pcm)
                            .ok_or_else(unavailable)?;
                        if source.set_state(gst::State::Ready).is_err() {
                            return Ok(false);
                        }
                    }
                    (chosen.roster_is_current(&roster)
                        && route.current(&state, &proof)
                        && Instant::now() < deadline)
                        .then_some(true)
                        .ok_or_else(unavailable)
                },
            );
            match ready {
                Some(Ok(true)) => Ok(source),
                Some(outcome) if release.close(&source) => {
                    outcome.and(Err(audio_device_unavailable(backend, checked.target())))
                }
                Some(_) | None => {
                    // No worker was started if the budget expired before READY.
                    // The retained leaf still belongs to release in either case.
                    Err(unavailable())
                }
            }
        });
        // Keep the exact proof-checking factory for rejoin. Do not even
        // probe the microphone while launching device-free standby.
        if defer {
            return Ok((resolved, factory, true));
        }
        let expires = self.release.deadline(VERIFIED_PROBE_MAX);
        #[cfg(test)]
        local.state.timing.note("begin probe");
        let result = probe_verified_audio(
            backend,
            &target,
            expires,
            Arc::clone(&factory),
            &self.release,
        );
        let result = if std::time::Instant::now() >= expires {
            #[cfg(test)]
            local.state.timing.note("probe deadline reached");
            Err(unavailable())
        } else {
            result
        };
        let missing = match result {
            Ok(()) => false,
            Err(_)
                if origin == StartOrigin::Internal
                    && !self.release.building_expired()
                    && self.release.can_open() =>
            {
                true
            }
            Err(error) => return Err(error),
        };
        #[cfg(test)]
        local.state.timing.note("probe finished; program open next");
        Ok((resolved, factory, missing))
    }
}

fn target_for(route: &BoundRoute) -> String {
    match &route.pipewire {
        Some(node) => node.target(),
        None => format!("hw:{},{}", route.native.card, route.native.pcm),
    }
}

impl BoundRoute {
    fn current(&self, state: &ProofState, proof: &str) -> bool {
        let Some(current) = native::snapshot(&state.root, state.rules, &state.key) else {
            #[cfg(test)]
            state.timing.note("native snapshot unavailable");
            return false;
        };
        #[cfg(test)]
        if state.timing.enabled() {
            let pcm = current
                .routes
                .iter()
                .find(|route| route.card == self.native.card && route.pcm == self.native.pcm);
            state.timing.note(match pcm {
                None => "native PCM absent",
                Some(route) if route.attachment.is_none() => "attachment evidence incomplete",
                Some(route) if route.attachment != self.native.attachment => "attachment changed",
                Some(_) => "attachment unchanged",
            });
        }
        current.routes.iter().any(|route| route == &self.native)
            && route_proof(&current, &self.native, Some(proof)).is_ok()
    }
}
