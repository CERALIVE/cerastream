//! STUN configuration, ICE candidates, and the live `webrtcbin` consumer for the
//! WebRTC remote-preview tier (Task 30, ADR-0002 §5).
//!
//! The pure types ([`StunConfig`], [`IceCandidate`]) compile under the default
//! features; the live `webrtcbin` wiring ([`WebrtcConsumer`]) is behind the
//! `webrtc` feature and skips when the gst-plugins-bad element is absent.

/// The default public STUN server (Google's well-known endpoint). Used when the
/// unified config does not pin a STUN server.
pub const DEFAULT_STUN_SERVER: &str = "stun://stun.l.google.com:19302";

/// STUN configuration for the remote-preview `webrtcbin`.
///
/// **TURN is intentionally out of v1** — there is no TURN field and none is
/// wired. v1 covers same-NAT / STUN-reflexive LAN reachability only; relayed
/// (TURN) connectivity is a documented follow-on, not a silent default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunConfig {
    server: Option<String>,
}

impl Default for StunConfig {
    fn default() -> Self {
        Self {
            server: Some(DEFAULT_STUN_SERVER.to_string()),
        }
    }
}

impl StunConfig {
    /// A config pinning an explicit STUN URI (`stun://host:port`).
    #[must_use]
    pub fn new(server: impl Into<String>) -> Self {
        Self {
            server: Some(server.into()),
        }
    }

    /// A config with no STUN server: host-candidate-only (the unreachable-peer
    /// path the ICE-failure test exercises).
    #[must_use]
    pub fn disabled() -> Self {
        Self { server: None }
    }

    /// The STUN URI `webrtcbin`'s `stun-server` property is set to, if any.
    #[must_use]
    pub fn server_uri(&self) -> Option<&str> {
        self.server.as_deref()
    }
}

/// A trickled ICE candidate, as carried in `preview-session` `signal` (`ice`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCandidate {
    /// The m-line index the candidate belongs to.
    pub sdp_m_line_index: u32,
    /// The SDP `candidate:` attribute value.
    pub candidate: String,
}

impl IceCandidate {
    #[must_use]
    pub fn new(sdp_m_line_index: u32, candidate: impl Into<String>) -> Self {
        Self {
            sdp_m_line_index,
            candidate: candidate.into(),
        }
    }
}

#[cfg(feature = "webrtc")]
pub use live::{WebrtcConsumer, WebrtcConsumerError, WEBRTC_ELEMENT_NAMES};

#[cfg(feature = "webrtc")]
mod live {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;
    use gstreamer_sdp as gst_sdp;
    use gstreamer_webrtc as gst_webrtc;

    use super::{IceCandidate, StunConfig};
    use crate::preview::framing::AccessUnit;

    /// The names the consumer's `webrtcbin` sub-pipeline elements carry, so a test
    /// can assert attach (all present) and detach (all gone) by introspection.
    pub const WEBRTC_ELEMENT_NAMES: [&str; 4] = [
        "webrtc_appsrc",
        "webrtc_inparse",
        "webrtc_pay",
        "webrtc_bin",
    ];

    /// A failure building or driving the live `webrtcbin` consumer.
    #[derive(Debug, Clone, thiserror::Error)]
    pub enum WebrtcConsumerError {
        /// A required GStreamer element (notably `webrtcbin`) is not installed.
        #[error("required GStreamer element '{0}' is not installed")]
        MissingElement(String),
        /// A GStreamer build/link/state operation failed.
        #[error("webrtc consumer: {0}")]
        Gst(String),
    }

    fn make(factory: &str, name: &str) -> Result<gst::Element, WebrtcConsumerError> {
        if gst::ElementFactory::find(factory).is_none() {
            return Err(WebrtcConsumerError::MissingElement(factory.to_string()));
        }
        gst::ElementFactory::make(factory)
            .name(name)
            .build()
            .map_err(|e| WebrtcConsumerError::Gst(format!("build '{factory}': {e}")))
    }

    /// The live `webrtcbin` consumer: a self-contained
    /// `appsrc → h264parse → rtph264pay → webrtcbin` sub-pipeline fed by Task 27's
    /// shared access-unit stream (no second encode). cerastream is the offerer.
    /// Dropping the consumer (or [`detach`](Self::detach)) brings the pipeline to
    /// `Null`, removing every `webrtcbin` element from the running graph.
    pub struct WebrtcConsumer {
        pipeline: gst::Pipeline,
        appsrc: gst_app::AppSrc,
        webrtcbin: gst::Element,
    }

    impl WebrtcConsumer {
        /// Build and start the consumer's sub-pipeline, applying the STUN config.
        ///
        /// # Errors
        /// [`WebrtcConsumerError::MissingElement`] when `webrtcbin` (or another
        /// element) is absent; [`WebrtcConsumerError::Gst`] on a build/link/state
        /// failure.
        pub fn attach(stun: &StunConfig) -> Result<Self, WebrtcConsumerError> {
            let pipeline = gst::Pipeline::with_name("webrtc_preview");
            let appsrc = make("appsrc", WEBRTC_ELEMENT_NAMES[0])?
                .dynamic_cast::<gst_app::AppSrc>()
                .map_err(|_| WebrtcConsumerError::Gst("appsrc cast".to_string()))?;
            appsrc.set_caps(Some(
                &gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build(),
            ));
            appsrc.set_format(gst::Format::Time);
            appsrc.set_is_live(true);
            appsrc.set_property("do-timestamp", true);

            let inparse = make("h264parse", WEBRTC_ELEMENT_NAMES[1])?;
            let pay = make("rtph264pay", WEBRTC_ELEMENT_NAMES[2])?;
            pay.set_property_from_str("config-interval", "-1");
            pay.set_property("pt", 96u32);
            let rtpcaps = make("capsfilter", "webrtc_rtpcaps")?;
            rtpcaps.set_property(
                "caps",
                gst::Caps::builder("application/x-rtp")
                    .field("media", "video")
                    .field("encoding-name", "H264")
                    .field("payload", 96i32)
                    .field("clock-rate", 90000i32)
                    .build(),
            );
            let webrtcbin = make("webrtcbin", WEBRTC_ELEMENT_NAMES[3])?;
            webrtcbin.set_property_from_str("bundle-policy", "max-bundle");
            if let Some(uri) = stun.server_uri() {
                webrtcbin.set_property("stun-server", uri);
            }

            let elements = [
                appsrc.upcast_ref::<gst::Element>(),
                &inparse,
                &pay,
                &rtpcaps,
                &webrtcbin,
            ];
            pipeline
                .add_many(elements)
                .map_err(|e| WebrtcConsumerError::Gst(format!("add: {e}")))?;
            gst::Element::link_many([
                appsrc.upcast_ref::<gst::Element>(),
                &inparse,
                &pay,
                &rtpcaps,
                &webrtcbin,
            ])
            .map_err(|e| WebrtcConsumerError::Gst(format!("link: {e}")))?;

            pipeline
                .set_state(gst::State::Playing)
                .map_err(|e| WebrtcConsumerError::Gst(format!("set PLAYING: {e}")))?;

            Ok(Self {
                pipeline,
                appsrc,
                webrtcbin,
            })
        }

        /// The `webrtcbin` element, for connecting `on-negotiation-needed` /
        /// `on-ice-candidate` and reading state.
        #[must_use]
        pub fn webrtcbin(&self) -> &gst::Element {
            &self.webrtcbin
        }

        /// The consumer's sub-pipeline, for introspecting the attached graph
        /// (e.g. asserting every `webrtcbin` element is present, then gone).
        #[must_use]
        pub fn pipeline(&self) -> &gst::Pipeline {
            &self.pipeline
        }

        /// Push one shared-leg access unit into the sender's `appsrc`.
        ///
        /// # Errors
        /// [`WebrtcConsumerError::Gst`] if the push fails (e.g. pipeline flushing).
        pub fn push_au(&self, au: &AccessUnit) -> Result<(), WebrtcConsumerError> {
            let buffer = gst::Buffer::from_slice(au.data.clone());
            self.appsrc
                .push_buffer(buffer)
                .map(|_| ())
                .map_err(|e| WebrtcConsumerError::Gst(format!("push_buffer: {e:?}")))
        }

        /// Apply the browser's answer SDP to `webrtcbin` (`set-remote-description`).
        ///
        /// # Errors
        /// [`WebrtcConsumerError::Gst`] if the SDP cannot be parsed.
        pub fn set_remote_answer(&self, sdp: &str) -> Result<(), WebrtcConsumerError> {
            let msg = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes())
                .map_err(|e| WebrtcConsumerError::Gst(format!("parse answer sdp: {e}")))?;
            let answer =
                gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, msg);
            self.webrtcbin
                .emit_by_name::<()>("set-remote-description", &[&answer, &None::<gst::Promise>]);
            Ok(())
        }

        /// Add a browser-trickled ICE candidate to `webrtcbin`.
        pub fn add_remote_candidate(&self, candidate: &IceCandidate) {
            self.webrtcbin.emit_by_name::<()>(
                "add-ice-candidate",
                &[&candidate.sdp_m_line_index, &candidate.candidate],
            );
        }

        /// Bring the sub-pipeline to `Null`, removing every `webrtcbin` element
        /// from the running graph and releasing all WebRTC resources.
        pub fn detach(self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }

    impl Drop for WebrtcConsumer {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_defaults_to_public_server_and_turn_is_absent() {
        let cfg = StunConfig::default();
        assert_eq!(cfg.server_uri(), Some(DEFAULT_STUN_SERVER));
        assert!(DEFAULT_STUN_SERVER.starts_with("stun://"));
        // disabled() is the host-candidate-only path the ICE-fail test uses.
        assert_eq!(StunConfig::disabled().server_uri(), None);
        assert_eq!(
            StunConfig::new("stun://t:1").server_uri(),
            Some("stun://t:1")
        );
    }
}
