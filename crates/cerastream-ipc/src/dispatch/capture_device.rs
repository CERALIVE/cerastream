//! Validate before storing a selection. A meter preference can outlive a
//! backend change, so it must be safe even if later interpreted by ALSA.

use super::{engine_fail, DispatchError, EngineError};
use crate::messages::AudioConfig;

pub(super) fn validate_audio(audio: &AudioConfig) -> Result<(), DispatchError> {
    if let Some(device) = &audio.device {
        validate_device(device)?;
    }
    for input in audio.inputs.iter().flatten() {
        if input.silent != Some(true) || input.device.is_some() {
            validate_device(input.device.as_deref().unwrap_or(&input.input_id))?;
        }
    }
    Ok(())
}

pub(super) fn validate_device(device: &str) -> Result<(), DispatchError> {
    let valid = match device.split_once(':') {
        Some(("hw" | "plughw", address)) => hardware(address),
        Some(("bluealsa", address)) => bluetooth(address),
        Some(_) => false,
        None => name(device) && !matches!(device, "file" | "tee"),
    };
    if valid {
        Ok(())
    } else {
        Err(engine_fail(EngineError::AudioDeviceNotFound(device.into())))
    }
}

// Bare card IDs, PipeWire names and serials, including legacy PCM aliases
// such as "USB Audio". Never rewrite a persisted spelling.
fn name(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && value.bytes().any(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
}

fn hardware(address: &str) -> bool {
    let mut parts = address.split(',');
    let card = parts.next().unwrap_or_default();
    if !name(card.strip_prefix("CARD=").unwrap_or(card)) {
        return false;
    }
    for key in ["DEV=", "SUBDEV="] {
        let Some(part) = parts.next() else {
            return true;
        };
        let index = part.strip_prefix(key).unwrap_or(part);
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    parts.next().is_none()
}

fn bluetooth(address: &str) -> bool {
    let Some((id, "sco" | "a2dp")) = address
        .strip_prefix("DEV=")
        .and_then(|s| s.split_once(",PROFILE="))
    else {
        return false;
    };
    id.len() == 17
        && id
            .split(':')
            .all(|pair| pair.len() == 2 && pair.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_guard_preserves_capture_vocabulary() {
        for id in [
            "default",
            "usbaudio",
            "hw:1",
            "hw:2,0",
            "plughw:4,0,1",
            "hw:CARD=Mic_4,DEV=0,SUBDEV=0",
            "plughw:CARD=usbaudio,DEV=0",
            "hw:CARD=USB Audio",
            "hw:CARD=fddf8000.i2s-i2s-hifi i2s-hifi-0",
            "alsa_input.usb-DJI_Pocket3.analog-stereo",
            "bluez_input.AA_BB_CC_DD_EE_FF.headset-head-unit",
            "104",
            "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco",
            "source",
            "silent-source",
            "embedded",
            "silence",
        ] {
            validate_device(id).unwrap();
        }
    }

    #[test]
    fn capture_guard_refuses_other_pcm_grammars() {
        for id in [
            "",
            "file",
            "tee",
            "file:example",
            "other:device",
            "hw:",
            "hw:0,1,2,3",
            "hw:CARD=bad/path",
            "hw:CARD=\"USB\"",
            "hw:1,DEV=0,OTHER=1",
            "hw:0,DEV=0\n",
            "plughw:{bad}",
            "node\0name",
            "file ",
            "foo|bar",
            "bluealsa:DEV=AA:BB:CC:DD:EE:FF,PROFILE=sco,OTHER=1",
        ] {
            assert!(validate_device(id).is_err(), "{id:?}");
        }
    }
}
