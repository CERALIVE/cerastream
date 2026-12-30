//! Program-audio decision logic: how a `start` request's audio config maps onto a
//! concrete audio branch ([`resolve_audio_plan`]), and the health-transition
//! [`AudioActuator`] that drives the device⇄silence `fallbackswitch` with
//! hysteresis and a bounded device-rebuild retry.
//!
//! Both are pure (millisecond-clock driven, no GStreamer), so the whole
//! semantics × failover × recovery × rebuild matrix is unit-testable without
//! hardware. The engine owns the GStreamer branch and a 250 ms polling task that
//! feeds this actuator the `fallbackswitch` `is-healthy` verdict.

use cerastream_ipc::messages::AudioMode;

/// The concrete audio branch a `start` request resolves to. `Device`/`Silence`
/// attach into the program `mpegtsmux`; `NetworkEmbedded` keeps the existing
/// demux-audio path; `Disabled` builds no audio at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPlan {
    /// No audio branch — a video-only program (`mode:"none"`).
    Disabled,
    /// A network source's embedded (demuxed) audio muxed into the program.
    NetworkEmbedded,
    /// The selected ALSA capture device (+ a silence failover companion leg).
    Device { device: String },
    /// A single silent audio leg — a valid track that is never a test tone.
    Silence,
}

/// `mode:"device"` was requested without an `audio.device`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceModeNeedsDevice;

/// Resolve the audio branch for a `start` request from the wire `mode`, the
/// trimmed `device`, and whether the video source is a network ingest.
///
/// An absent `mode` is inferred to preserve legacy behavior: a present device ⇒
/// `device`, otherwise `default`. `mode:"device"` with no device is the one
/// error — a typed start failure at the call site.
///
/// # Errors
/// [`DeviceModeNeedsDevice`] when `mode:"device"` carries no device.
pub fn resolve_audio_plan(
    mode: Option<AudioMode>,
    device: Option<&str>,
    is_network: bool,
) -> Result<AudioPlan, DeviceModeNeedsDevice> {
    let device = device.map(str::trim).filter(|d| !d.is_empty());
    let mode = mode.unwrap_or({
        if device.is_some() {
            AudioMode::Device
        } else {
            AudioMode::Default
        }
    });
    match mode {
        AudioMode::None => Ok(AudioPlan::Disabled),
        AudioMode::Device => match device {
            Some(d) => Ok(AudioPlan::Device {
                device: d.to_string(),
            }),
            None => Err(DeviceModeNeedsDevice),
        },
        AudioMode::Default => {
            if let Some(d) = device {
                Ok(AudioPlan::Device {
                    device: d.to_string(),
                })
            } else if is_network {
                Ok(AudioPlan::NetworkEmbedded)
            } else {
                Ok(AudioPlan::Silence)
            }
        }
    }
}

/// Starvation budget before the device leg is failed over to silence.
pub const FAILOVER_AFTER_MS: u64 = 1000;
/// Continuous-recovery budget before a healthy device leg is re-selected.
pub const RECOVER_AFTER_MS: u64 = 2000;
/// Bounded retry cadence for rebuilding a failed ALSA branch.
pub const REBUILD_EVERY_MS: u64 = 3000;

/// Which leg of the device⇄silence `fallbackswitch` the actuator has selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioLeg {
    /// The ALSA capture leg.
    Device,
    /// The `audiotestsrc wave=silence` companion leg.
    Silence,
}

/// The GStreamer-side effect an [`AudioActuator::poll`] tick asks the engine to
/// apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAction {
    /// Nothing to do this tick.
    None,
    /// Point `active-pad` at the silence leg (device starved past the budget).
    SelectSilence,
    /// Point `active-pad` back at the (recovered) device leg.
    SelectDevice,
    /// Recreate the ALSA source element, re-link it, and sync its state.
    RebuildDevice,
}

/// Drives the device⇄silence switch from the device leg's `is-healthy` verdict
/// with hysteresis: a starve longer than [`FAILOVER_AFTER_MS`] fails over to
/// silence; a continuous recovery longer than [`RECOVER_AFTER_MS`] re-selects the
/// device; while failed, the ALSA branch is rebuilt every [`REBUILD_EVERY_MS`].
#[derive(Debug, Clone)]
pub struct AudioActuator {
    active: AudioLeg,
    unhealthy_since_ms: Option<u64>,
    healthy_since_ms: Option<u64>,
    last_rebuild_ms: Option<u64>,
}

impl Default for AudioActuator {
    fn default() -> Self {
        Self {
            active: AudioLeg::Device,
            unhealthy_since_ms: None,
            healthy_since_ms: None,
            last_rebuild_ms: None,
        }
    }
}

impl AudioActuator {
    /// A fresh actuator that starts on the device leg (the initial `active-pad`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The leg currently selected.
    #[cfg(test)]
    #[must_use]
    pub fn active(&self) -> AudioLeg {
        self.active
    }

    /// Go to silence now. A capture that ended is not late: only a rebuild brings it back,
    /// and those start from silence, so the starvation budget would just leave a hole.
    pub fn lose(&mut self, now_ms: u64) -> AudioAction {
        if self.active == AudioLeg::Silence {
            return self.poll(false, now_ms);
        }
        self.active = AudioLeg::Silence;
        self.last_rebuild_ms = Some(now_ms);
        AudioAction::SelectSilence
    }

    /// Advance the state machine one tick from the device leg's health verdict at
    /// `now_ms` (a monotonic millisecond clock) and return the switch effect.
    pub fn poll(&mut self, device_healthy: bool, now_ms: u64) -> AudioAction {
        if device_healthy {
            self.unhealthy_since_ms = None;
            self.last_rebuild_ms = None;
            match self.active {
                AudioLeg::Device => {
                    self.healthy_since_ms = None;
                    AudioAction::None
                }
                AudioLeg::Silence => {
                    let since = *self.healthy_since_ms.get_or_insert(now_ms);
                    if now_ms.saturating_sub(since) >= RECOVER_AFTER_MS {
                        self.active = AudioLeg::Device;
                        self.healthy_since_ms = None;
                        AudioAction::SelectDevice
                    } else {
                        AudioAction::None
                    }
                }
            }
        } else {
            self.healthy_since_ms = None;
            let since = *self.unhealthy_since_ms.get_or_insert(now_ms);
            if self.active == AudioLeg::Device {
                if now_ms.saturating_sub(since) >= FAILOVER_AFTER_MS {
                    self.lose(now_ms)
                } else {
                    AudioAction::None
                }
            } else {
                let last = *self.last_rebuild_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(last) >= REBUILD_EVERY_MS {
                    self.last_rebuild_ms = Some(now_ms);
                    AudioAction::RebuildDevice
                } else {
                    AudioAction::None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_none_disables_audio() {
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::None), Some("usbaudio"), false).unwrap(),
            AudioPlan::Disabled
        );
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::None), None, true).unwrap(),
            AudioPlan::Disabled,
            "none on a network source suppresses embedded audio too"
        );
    }

    #[test]
    fn plan_device_requires_a_device() {
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::Device), Some("usbaudio"), false).unwrap(),
            AudioPlan::Device {
                device: "usbaudio".into()
            }
        );
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::Device), Some("  "), false),
            Err(DeviceModeNeedsDevice),
            "a blank device is no device"
        );
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::Device), None, false),
            Err(DeviceModeNeedsDevice)
        );
    }

    #[test]
    fn plan_default_routes_network_embedded_else_device_else_silence() {
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::Default), None, true).unwrap(),
            AudioPlan::NetworkEmbedded
        );
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::Default), Some("usbaudio"), false).unwrap(),
            AudioPlan::Device {
                device: "usbaudio".into()
            }
        );
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::Default), None, false).unwrap(),
            AudioPlan::Silence,
            "a capture source with no device gets a silent track, never a tone"
        );
        assert_eq!(
            resolve_audio_plan(Some(AudioMode::Default), Some("usbaudio"), true).unwrap(),
            AudioPlan::Device {
                device: "usbaudio".into()
            },
            "an explicit device on a network source wins over embedded"
        );
    }

    #[test]
    fn omitted_mode_preserves_legacy_inference() {
        assert_eq!(
            resolve_audio_plan(None, Some("usbaudio"), false).unwrap(),
            AudioPlan::Device {
                device: "usbaudio".into()
            },
            "device present ⇒ device (legacy alsasrc leg)"
        );
        assert_eq!(
            resolve_audio_plan(None, None, true).unwrap(),
            AudioPlan::NetworkEmbedded,
            "network + no device ⇒ embedded (legacy)"
        );
        assert_eq!(
            resolve_audio_plan(None, None, false).unwrap(),
            AudioPlan::Silence
        );
    }

    fn drive(actuator: &mut AudioActuator, healthy: bool, now_ms: u64) -> AudioAction {
        actuator.poll(healthy, now_ms)
    }

    #[test]
    fn healthy_device_stays_selected() {
        let mut a = AudioActuator::new();
        assert_eq!(drive(&mut a, true, 0), AudioAction::None);
        assert_eq!(drive(&mut a, true, 5000), AudioAction::None);
        assert_eq!(a.active(), AudioLeg::Device);
    }

    #[test]
    fn starvation_fails_over_to_silence_only_after_the_budget() {
        let mut a = AudioActuator::new();
        assert_eq!(drive(&mut a, true, 0), AudioAction::None);
        // First unhealthy tick starts the starvation clock; still on the device.
        assert_eq!(drive(&mut a, false, 100), AudioAction::None);
        assert_eq!(drive(&mut a, false, 600), AudioAction::None);
        assert_eq!(a.active(), AudioLeg::Device);
        // 1 s of continuous starvation (from the 100 ms onset) ⇒ fail to silence.
        assert_eq!(drive(&mut a, false, 1100), AudioAction::SelectSilence);
        assert_eq!(a.active(), AudioLeg::Silence);
    }

    #[test]
    fn silence_rebuilds_the_device_every_three_seconds_and_recovers_after_two() {
        let mut a = AudioActuator::new();
        drive(&mut a, true, 0);
        assert_eq!(drive(&mut a, false, 100), AudioAction::None);
        assert_eq!(drive(&mut a, false, 1100), AudioAction::SelectSilence);
        // No rebuild before the 3 s cadence elapses since failover.
        assert_eq!(drive(&mut a, false, 2100), AudioAction::None);
        assert_eq!(drive(&mut a, false, 4100), AudioAction::RebuildDevice);
        assert_eq!(drive(&mut a, false, 5100), AudioAction::None);
        assert_eq!(drive(&mut a, false, 7100), AudioAction::RebuildDevice);
        // Device comes back: hold on silence until 2 s continuous health, then swap.
        assert_eq!(drive(&mut a, true, 7600), AudioAction::None);
        assert_eq!(drive(&mut a, true, 9000), AudioAction::None);
        assert_eq!(drive(&mut a, true, 9600), AudioAction::SelectDevice);
        assert_eq!(a.active(), AudioLeg::Device);
    }

    #[test]
    fn a_recovery_blip_resets_the_two_second_timer() {
        let mut a = AudioActuator::new();
        drive(&mut a, true, 0);
        drive(&mut a, false, 100);
        assert_eq!(drive(&mut a, false, 1100), AudioAction::SelectSilence);
        assert_eq!(a.active(), AudioLeg::Silence);
        // Healthy for ~1.4 s, then a blip resets the continuous-recovery timer.
        assert_eq!(drive(&mut a, true, 1200), AudioAction::None);
        assert_eq!(drive(&mut a, false, 2800), AudioAction::None);
        assert_eq!(drive(&mut a, true, 3000), AudioAction::None);
        // Only 2 s of UNBROKEN health (from 3000 ms) re-selects the device.
        assert_eq!(drive(&mut a, true, 5000), AudioAction::SelectDevice);
    }
}
