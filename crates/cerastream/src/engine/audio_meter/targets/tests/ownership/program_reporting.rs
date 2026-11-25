use super::*;
use cerastream_ipc::events::MeterUnavailableReason;

fn park_legacy_during_playback() -> (Rig, Sender<bool>, Event) {
    let (mut rig, ack) = Rig::new();
    rig.tick(2);
    rig.meter
        .begin_stream(&MeterMode::Device(CARD.to_owned()), PW, rig.clock.now())
        .expect("compatible PipeWire launch");
    rig.meter.confirm_stream(true, rig.clock.now());
    let published = rig.meter.note_streaming_level(
        AudioLevel::new(0, vec![-32.0], vec![-19.0]),
        rig.clock.now(),
    );
    let program = Event::audio_level(WireOwner::Streaming, None, &[-32.0], &[-19.0]);
    assert_eq!(published.as_slice(), std::slice::from_ref(&program));
    rig.meter.factory.device_error.set(true);
    assert_eq!(rig.tick(1), [], "the first park must not publish");
    assert_eq!(rig.meter.snapshot().as_ref(), Some(&program));
    (rig, ack, program)
}

#[test]
fn legacy_idle_retirement_preserves_program_hydration() {
    for reply in [Some(true), Some(false), None] {
        let (mut rig, ack, program) = park_legacy_during_playback();
        assert_eq!(
            rig.tick(1),
            [],
            "ordinary reconcile retires the parked host"
        );
        assert!(rig.meter.live.is_none(), "the legacy host really retired");
        assert!(rig.meter.program_is_playing());
        assert!(rig.first_held.get(), "retirement did not verify release");
        rig.assert_routes(&[(PW, OLD)]);
        assert_eq!(rig.meter.snapshot().as_ref(), Some(&program));

        if let Some(reply) = reply {
            ack.send(reply)
                .expect("retired capture retains the release reply");
        }
        drop(ack);
        rig.meter.factory.fail_next_open = reply == Some(true);
        assert_eq!(rig.tick(1), []);
        if reply == Some(true) {
            assert!(!rig.first_held.get(), "verified release lifts the fence");
            assert!(rig.meter.live.is_none(), "the replacement open failed");
            rig.assert_routes(&[(PW, OLD), (PW, OLD)]);
            assert_eq!(rig.meter.snapshot().as_ref(), Some(&program));
            assert_eq!(rig.tick(1), []);
            assert!(rig.meter.live.is_some(), "the next idle open succeeded");
            rig.assert_routes(&[(PW, OLD), (PW, OLD), (PW, OLD)]);
        } else {
            assert!(rig.first_held.get(), "failed or lost reply did not release");
            rig.assert_routes(&[(PW, OLD)]);
        }
        assert_eq!(rig.meter.snapshot(), Some(program));
    }
}

#[test]
fn legacy_idle_retirement_keeps_the_original_program_deadline() {
    for reopen in [false, true] {
        let (mut rig, ack, _) = park_legacy_during_playback();
        assert_eq!(rig.tick(1), []);
        assert!(rig.meter.live.is_none());
        if reopen {
            ack.send(true).expect("verified idle release");
        }

        assert_eq!(rig.tick(8), [], "no stall through 1.8 seconds");
        assert_eq!(rig.meter.live.is_some(), reopen);
        let unavailable = Event::audio_level_unavailable(MeterUnavailableReason::NoDevice);
        assert_eq!(
            rig.tick(1).as_slice(),
            std::slice::from_ref(&unavailable),
            "the program stalls exactly two seconds from its last sample (reopen={reopen})"
        );
        assert_eq!(rig.meter.snapshot().as_ref(), Some(&unavailable));
        assert_eq!(rig.tick(11), [], "one marker per continuous stall");
        assert!(
            rig.meter
                .publish_program_level(
                    (AudioLevel::new(0, vec![-32.0], vec![-19.0]), Vec::new()),
                    None,
                    rig.clock.now()
                )
                .is_empty(),
            "a held frame without a fresh tail delivery cannot recover a stall"
        );
        assert_eq!(rig.meter.snapshot(), Some(unavailable));
    }
}

#[test]
fn a_real_program_end_discards_the_report_and_the_next_playing_starts_its_own_clock() {
    for switch_to_targets in [false, true] {
        let (mut rig, _pending_ack, program) = park_legacy_during_playback();
        assert_eq!(rig.tick(1), []);
        assert!(rig.meter.live.is_none());
        if switch_to_targets {
            rig.meter.set_targets(&[target("mic", CARD)]);
            assert_eq!(rig.tick(1), []);
        }
        assert_eq!(rig.meter.snapshot(), Some(program));

        let now = rig.clock.now();
        let reason = if switch_to_targets {
            MeterUnavailableReason::Handoff
        } else {
            MeterUnavailableReason::NoDevice
        };
        assert_eq!(
            rig.meter.stream_stopping(now),
            [Event::audio_level_unavailable(reason)]
        );
        assert_eq!(
            rig.meter.snapshot(),
            None,
            "Stop invalidates hydration immediately"
        );
        assert_eq!(
            rig.meter.stream_released(now),
            [],
            "release does not repeat Stop"
        );
        assert_eq!(rig.meter.snapshot(), None);

        rig.tick(1);
        let now = rig.clock.now();
        rig.meter
            .begin_stream(&MeterMode::Device(CARD.to_owned()), PW, now)
            .expect("the new PipeWire program needs no exclusive idle release");
        assert_eq!(rig.meter.confirm_stream(true, now), []);
        assert_eq!(
            rig.meter.snapshot(),
            None,
            "no level yet for the new program"
        );
        assert_eq!(rig.tick(10), [], "including the old program's deadline");
        let stall = Event::audio_level_unavailable(MeterUnavailableReason::NoDevice);
        assert_eq!(rig.tick(1).as_slice(), std::slice::from_ref(&stall));
        assert_eq!(rig.meter.snapshot(), Some(stall));
        assert!(rig.first_held.get(), "program Stop was not an idle release");
        rig.assert_routes(&[(PW, OLD)]);
    }
}
