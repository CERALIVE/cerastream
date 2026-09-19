use cerastream_ipc::events::ActiveEncode;
use serde_json::json;

#[test]
fn skip_to_live_count_round_trips_when_measured() {
    // Given a session that explicitly reports zero or multiple decisions.
    for count in [0_u64, 1, 4] {
        let wire = json!({
            "codec": "h264", "resolution": "1280x720", "framerate": 30.0,
            "skip_to_live": count
        });
        // When the public contract decodes and re-encodes it.
        let decoded: ActiveEncode = serde_json::from_value(wire.clone()).unwrap();
        let encoded = serde_json::to_value(decoded).unwrap();
        // Then the count is retained, including a measured zero.
        assert_eq!(encoded, wire);
    }
}

#[test]
fn skip_to_live_is_absent_when_the_emitter_did_not_measure_it() {
    // Given a legacy emitter, or a constructor with no optional observations.
    let wire = json!({"codec": "h264", "resolution": "1280x720", "framerate": 30.0});
    let constructed = ActiveEncode::new("h264".into(), "1280x720".into(), 30.0);
    // When the legacy status is decoded.
    let decoded: ActiveEncode = serde_json::from_value(wire.clone()).unwrap();
    // Then neither path invents a zero.
    assert_eq!(decoded, constructed);
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
}

#[test]
fn skip_to_live_rejects_invalid_counts() {
    for count in [json!(-1), json!(1.5), json!("4")] {
        // Given an invalid counter on the wire.
        let wire = json!({
            "codec": "h264", "resolution": "1280x720", "framerate": 30.0,
            "skip_to_live": count
        });
        // When the public contract decodes it, then it must reject it.
        assert!(serde_json::from_value::<ActiveEncode>(wire).is_err());
    }
}
