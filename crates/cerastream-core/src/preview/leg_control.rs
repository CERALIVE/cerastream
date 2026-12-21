//! The activation contract between the preview WebSocket server and the shared
//! encode leg (Task 27): the typed source-failure reasons the server surfaces to a
//! client, the activation outcome, and the [`LegControl`] hook the gst director
//! implements. Pure — no tokio, no GStreamer.

use super::framing::CodecConfig;

#[derive(Clone, Default, Debug, PartialEq, serde::Deserialize)]
pub struct PreviewCapture {
    pub source_orientation: Option<String>,
    pub input_mode: Option<String>,
    pub resolution: Option<String>,
    pub framerate: Option<f64>,
}

/// A typed reason the on-demand idle preview could not produce frames for a
/// connecting client. Emitted as a `{"type":"preview-error","reason":...}` text
/// frame on the same control channel as `codec-config`; CeraUI (Todo 11) switches
/// on `reason` to render a distinct, honest state instead of an endless
/// "Connecting…".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewSourceFailure {
    SourceOrientationUnavailable,
    /// CeraUI has applied no capture device (`start` never carried an `input_id`).
    NoSourceApplied,
    /// The applied `input_id` matches no discovered device — an unknown id, or the
    /// device was unplugged.
    SourceUnavailable,
    /// The capture device is already held elsewhere (V4L2 `EBUSY`).
    DeviceBusy,
    /// The preview pipeline failed to build or reach PLAYING for any other reason.
    PipelineFailed,
    /// A same-codec PASSTHROUGH stream is live: there is no engine encoder to tap,
    /// so streaming preview is unavailable this iteration (decode-for-preview during
    /// passthrough is a documented follow-up). CeraUI renders its own calm band.
    PassthroughActive,
    /// The concurrent WebRTC remote-session cap is reached (ADR-0006 §4): the third
    /// session is rejected before any `webrtcbin` is created.
    RejectedLimit,
}

impl PreviewSourceFailure {
    /// The stable wire string CeraUI switches on.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PreviewSourceFailure::SourceOrientationUnavailable => "source-orientation-unavailable",
            PreviewSourceFailure::NoSourceApplied => "no-source-applied",
            PreviewSourceFailure::SourceUnavailable => "source-unavailable",
            PreviewSourceFailure::DeviceBusy => "device-busy",
            PreviewSourceFailure::PipelineFailed => "pipeline-failed",
            PreviewSourceFailure::PassthroughActive => "passthrough-active",
            PreviewSourceFailure::RejectedLimit => "rejected-limit",
        }
    }

    /// The `type:"preview-error"` control-channel text frame for this failure.
    #[must_use]
    pub fn to_json(self) -> String {
        serde_json::json!({ "type": "preview-error", "reason": self.as_str() }).to_string()
    }
}

/// The outcome of activating the shared preview leg for a connecting consumer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewActivation {
    /// A publisher this activation STARTED is (or will shortly be) producing. It
    /// publishes its own decoder init, so there is nothing to replay and nothing
    /// to tell the client.
    Active,
    /// The publisher was ALREADY running and this activation merely re-opened the
    /// gate in front of it — a live stream's program tap, whose sidecar `mp4mux`
    /// emits `ftyp`+`moov` exactly ONCE per session.
    ///
    /// Such a publisher never publishes a second init, so a consumer that arrives
    /// after the first one is on the wire has no way to obtain it: `broadcast`
    /// does not replay to a late subscriber, and the server's own per-tier cache
    /// is deliberately cleared on every activation (a REBUILT publisher's cached
    /// init would describe a pipeline that no longer exists). The activation
    /// therefore carries the init the live publisher already published — the only
    /// copy whose lifetime is provably that of the publisher itself.
    ///
    /// `None` when the live publisher has not published one yet: a fresh init is
    /// already on its way to every subscriber, so there is nothing to replay.
    ///
    /// Without this, MSE is dead for the whole session after its first dial —
    /// `sent_config` is settable only by an explicit `Config`, so every fMP4
    /// segment is dropped and the viewer hangs with no error to descend on.
    /// WebCodecs hides the defect by rebuilding its config from the next keyframe.
    Resumed(Option<CodecConfig>),
    /// A typed failure the server emits to the client as a `preview-error` frame.
    Failed(PreviewSourceFailure),
}

/// Activation hook for the shared encode leg. Implemented by the gst director
/// ([`super::leg`] / the engine's preview director); a no-op in headless tests.
pub trait LegControl: Send + Sync {
    /// A warm dial may reuse cached configuration only if its source still matches.
    fn open_preview(
        &self,
        input_id: Option<&str>,
        _capture: PreviewCapture,
        activate: bool,
    ) -> Option<PreviewActivation> {
        if activate {
            Some(self.activate(input_id))
        } else {
            self.session_failure().map(PreviewActivation::Failed)
        }
    }
    /// A consumer connected: bring the shared preview up, previewing the applied
    /// capture device `input_id` (the client's resolved device id, or `None` when
    /// none was applied / a reconnect omitted it). Returns a typed outcome so the
    /// server can surface a failure to the client.
    fn activate(&self, input_id: Option<&str>) -> PreviewActivation;
    /// Current live-session failure, without reactivating or changing the source.
    fn session_failure(&self) -> Option<PreviewSourceFailure> {
        None
    }
    /// The last consumer left: return the shared preview to idle.
    fn deactivate(&self);

    fn mse_consumer_started(&self) {}
    fn mse_consumer_stopped(&self) {}
}

/// A [`LegControl`] that does nothing — for hosts/tests without a live pipeline.
pub struct NoopLeg;

impl LegControl for NoopLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        PreviewActivation::Active
    }
    fn deactivate(&self) {}
}

#[cfg(test)]
mod tests {
    use super::PreviewSourceFailure;

    #[test]
    fn failure_frames_carry_the_stable_wire_reason() {
        let cases = [
            (PreviewSourceFailure::NoSourceApplied, "no-source-applied"),
            (
                PreviewSourceFailure::SourceUnavailable,
                "source-unavailable",
            ),
            (PreviewSourceFailure::DeviceBusy, "device-busy"),
            (PreviewSourceFailure::PipelineFailed, "pipeline-failed"),
            (PreviewSourceFailure::RejectedLimit, "rejected-limit"),
        ];
        for (failure, wire) in cases {
            assert_eq!(failure.as_str(), wire);
            let json: serde_json::Value =
                serde_json::from_str(&failure.to_json()).expect("failure frame is valid json");
            assert_eq!(json["type"], "preview-error");
            assert_eq!(json["reason"], wire);
        }
    }
}
