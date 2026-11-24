//! Literal witnesses for the additive idle-meter and source-follow wire contract (0.27.0).
use cerastream_ipc::constants::{
    AUDIO_IDLE_INPUT_METERS_FEATURE, AUDIO_MIX_SOURCE_FOLLOW_FEATURE, AUDIO_SILENCE_INPUT_ID,
    AUDIO_SILENT_SOURCE_INPUT_ID, AUDIO_SOURCE_INPUT_ID,
};
use cerastream_ipc::events::{AudioInputMeterState, Event, MeterInputState};
use cerastream_ipc::messages::{
    AudioBackendWire, AudioInputConfig, AudioLaunch, AudioMixState, GetAudioMixResult,
    SessionAudio, SetMeterTargetsParams, SetMeterTargetsResult, StartResult, SwitchAudioParams,
    SwitchAudioResult,
};
use cerastream_ipc::start_attempt::AttemptStartResult;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

fn round_trip<T: DeserializeOwned + Serialize>(wire: Value) -> T {
    let decoded: T = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), wire);
    decoded
}

fn session_audio(event: &Event) -> &SessionAudio {
    let Event::Status { session_audio, .. } = event else {
        panic!("expected a status event, got {event:?}");
    };
    session_audio
}

fn input_states(event: &Event) -> &[AudioInputMeterState] {
    let Event::AudioLevel { input_states, .. } = event else {
        panic!("expected an audio-level event, got {event:?}");
    };
    input_states
}

#[test]
fn every_new_field_is_absent_when_unset_and_legacy_payloads_decode() {
    let input: AudioInputConfig = round_trip(json!({"input_id": "hw:CARD=USB", "tracks": [1]}));
    assert_eq!((input.silent, input.device), (None, None));
    let state: AudioMixState = round_trip(json!({
        "input_id": "embedded", "gain_db": -6.5, "mute": false, "delay_ms": 125
    }));
    assert_eq!((state.bound_device, state.tracks), (None, None));
    let switch: SwitchAudioParams = round_trip(json!({"audio_input_id": "audio0", "mode": "auto"}));
    assert_eq!(switch.input_id, None);
    let switched: SwitchAudioResult =
        round_trip(json!({"active_audio_input": "audio0", "mode": "manual"}));
    assert_eq!(switched.bound_device, None);
    let started: StartResult = round_trip(json!({"session_id": "cs-1", "state": "streaming"}));
    assert_eq!(started.session_audio, SessionAudio::default());
    let status: Event = round_trip(json!({
        "type": "status", "seq": 1, "state": "streaming", "streaming": true
    }));
    assert_eq!(session_audio(&status), &SessionAudio::default());
    let level: Event = round_trip(json!({
        "type": "audio-level", "seq": 2, "unavailable": true, "reason": "no_device"
    }));
    assert!(input_states(&level).is_empty());
    let empty: Event = serde_json::from_value(json!({
        "type": "audio-level", "seq": 3, "input_states": []
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(empty).unwrap(),
        json!({"type": "audio-level", "seq": 3}),
        "an empty state list stays off the wire, like `inputs`"
    );
}

#[test]
fn set_meter_targets_round_trips_with_and_without_a_backend_override() {
    let params: SetMeterTargetsParams = round_trip(json!({"targets": [
        {"input_id": "source", "device": "hw:CARD=HDMI", "backend": "alsa"},
        {"input_id": "hw:CARD=USB", "device": "hw:CARD=USB"}
    ]}));
    assert_eq!(params.targets[0].backend, Some(AudioBackendWire::Alsa));
    assert_eq!(params.targets[1].backend, None);
    let result: SetMeterTargetsResult = round_trip(json!({"targets": [
        {"input_id": "source", "device": "hw:CARD=HDMI", "backend": "pipewire"}
    ]}));
    assert_eq!(result.targets[0].backend, Some(AudioBackendWire::Pipewire));
    round_trip::<SetMeterTargetsParams>(json!({"targets": []}));
}

#[test]
fn a_target_missing_input_id_or_device_or_naming_an_unknown_backend_does_not_decode() {
    for target in [
        json!({"device": "hw:CARD=USB"}),
        json!({"input_id": "source"}),
        json!({"input_id": "source", "device": "hw:CARD=USB", "backend": "jack"}),
    ] {
        assert!(
            serde_json::from_value::<SetMeterTargetsParams>(json!({ "targets": [target] }))
                .is_err(),
            "{target} must be refused"
        );
    }
    assert!(serde_json::from_value::<SetMeterTargetsParams>(json!({})).is_err());
}

#[test]
fn input_states_list_every_target_beside_the_unchanged_level_shape() {
    for (state, wire) in [
        (MeterInputState::Level, "level"),
        (MeterInputState::Quiet, "quiet"),
        (MeterInputState::Muted, "muted"),
        (MeterInputState::NoSignal, "no_signal"),
        (MeterInputState::Absent, "absent"),
        (MeterInputState::Busy, "busy"),
        (MeterInputState::Unsupported, "unsupported"),
        (MeterInputState::Stale, "stale"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<MeterInputState>(json!(wire)).unwrap(),
            state
        );
    }
    let event: Event = round_trip(json!({
        "type": "audio-level", "seq": 5,
        "inputs": [{"input_id": "source", "channels": 2,
                    "rms_db": [-20.0, -21.0], "peak_db": [-6.0, -7.0]}],
        "input_states": [{"input_id": "source", "state": "level"},
                         {"input_id": "hw:CARD=USB", "state": "no_signal"}]
    }));
    assert_eq!(
        input_states(&event),
        [
            AudioInputMeterState {
                input_id: "source".into(),
                state: MeterInputState::Level,
            },
            AudioInputMeterState {
                input_id: "hw:CARD=USB".into(),
                state: MeterInputState::NoSignal,
            },
        ]
    );
}

#[test]
fn no_signal_is_a_target_state_and_never_a_legacy_reason() {
    assert!(serde_json::from_value::<Event>(json!({
        "type": "audio-level", "seq": 1, "unavailable": true, "reason": "no_signal"
    }))
    .is_err());
    // The producer enum is closed; the bindings keep the token open for older readers.
    assert!(serde_json::from_value::<Event>(json!({
        "type": "audio-level", "seq": 1,
        "input_states": [{"input_id": "source", "state": "humming"}]
    }))
    .is_err());
}

#[test]
fn switch_audio_rebinds_a_named_leg_to_a_device_or_to_silence() {
    for device in [AUDIO_SILENCE_INPUT_ID, "hw:CARD=USB"] {
        let params: SwitchAudioParams = round_trip(json!({
            "audio_input_id": device, "input_id": AUDIO_SOURCE_INPUT_ID
        }));
        assert_eq!(params.audio_input_id, device);
        assert_eq!(params.input_id.as_deref(), Some("source"));
        let result: SwitchAudioResult = round_trip(json!({
            "active_audio_input": "source", "mode": "manual", "bound_device": device
        }));
        assert_eq!(result.bound_device.as_deref(), Some(device));
    }
    assert_eq!(AUDIO_SILENCE_INPUT_ID, "silence");
    assert_eq!(AUDIO_SOURCE_INPUT_ID, "source");
}

#[test]
fn start_inputs_name_the_source_leg_device_and_the_silent_source_leg() {
    let source: AudioInputConfig = round_trip(json!({
        "input_id": "source", "tracks": [1], "device": "hw:CARD=USB"
    }));
    assert_eq!(source.device.as_deref(), Some("hw:CARD=USB"));
    let embedded: AudioInputConfig = round_trip(json!({
        "input_id": "source", "tracks": [1], "device": "embedded"
    }));
    assert_eq!(embedded.device.as_deref(), Some("embedded"));
    let silent: AudioInputConfig = round_trip(json!({
        "input_id": "silent-source", "tracks": [1], "silent": true
    }));
    assert_eq!(silent.silent, Some(true));
    assert_eq!(AUDIO_SILENT_SOURCE_INPUT_ID, "silent-source");
}

#[test]
fn get_audio_mix_reports_the_session_and_each_legs_bound_device_and_running_tracks() {
    let result: GetAudioMixResult = round_trip(json!({"session_seq": 7, "inputs": [
        {"input_id": "source", "gain_db": -3.0, "mute": false, "delay_ms": 120,
         "bound_device": "hw:CARD=HDMI", "tracks": [1]},
        {"input_id": "hw:CARD=USB", "gain_db": 0.0, "mute": true, "delay_ms": 0,
         "bound_device": "hw:CARD=USB", "tracks": [1, 2]}
    ]}));
    assert_eq!(result.session_seq, 7);
    assert_eq!(result.inputs[1].tracks.as_deref(), Some(&[1, 2][..]));
    assert!(serde_json::from_value::<GetAudioMixResult>(json!({"inputs": []})).is_err());
}

#[test]
fn session_audio_reports_launch_device_and_silence_on_start_and_status() {
    for (launch, wire) in [
        (AudioLaunch::None, "none"),
        (AudioLaunch::Silence, "silence"),
        (AudioLaunch::Single, "single"),
        (AudioLaunch::Mix, "mix"),
    ] {
        assert_eq!(serde_json::to_value(launch).unwrap(), wire);
        let started: StartResult = round_trip(json!({
            "session_id": "cs-2", "state": "streaming", "session_seq": 4, "audio_launch": wire
        }));
        assert_eq!(started.session_audio.audio_launch, Some(launch));
    }
    let started: StartResult = round_trip(json!({
        "session_id": "cs-3", "state": "starting", "session_seq": 5,
        "audio_launch": "single", "audio_device": "hw:CARD=USB", "audio_silenced": false
    }));
    assert_eq!(
        started.session_audio,
        SessionAudio {
            session_seq: Some(5),
            audio_launch: Some(AudioLaunch::Single),
            audio_device: Some("hw:CARD=USB".into()),
            audio_silenced: Some(false),
        }
    );
    let scoped: AttemptStartResult = round_trip(json!({
        "session_id": "cs-4", "state": "streaming", "session_seq": 6, "audio_launch": "mix",
        "attempt_id": "987fa037-ff9a-4dfa-b1e3-1c23ef05a6ca"
    }));
    assert_eq!(scoped.started.session_audio.session_seq, Some(6));
    let status: Event = round_trip(json!({
        "type": "status", "seq": 9, "state": "streaming", "streaming": true,
        "session_seq": 5, "audio_launch": "single", "audio_device": "hw:CARD=USB",
        "audio_silenced": true
    }));
    assert_eq!(session_audio(&status).audio_silenced, Some(true));
}

#[test]
fn the_two_feature_tokens_are_defined_at_their_wire_values() {
    assert_eq!(AUDIO_IDLE_INPUT_METERS_FEATURE, "audio-idle-input-meters");
    assert_eq!(AUDIO_MIX_SOURCE_FOLLOW_FEATURE, "audio-mix-source-follow");
}
