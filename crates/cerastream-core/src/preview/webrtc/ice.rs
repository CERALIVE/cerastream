//! STUN configuration, ICE candidates, and the live `webrtcbin` consumer for the
//! WebRTC remote-preview tier (Task 30, ADR-0002 §5).
//!
//! The pure types ([`StunConfig`], [`IceCandidate`]) compile under the default
//! features; the live `webrtcbin` wiring ([`WebrtcConsumer`]) is behind the
//! `webrtc` feature and skips when the gst-plugins-bad element is absent.

/// STUN configuration for the remote-preview `webrtcbin`.
///
/// **Host-ICE-only LAN policy (ADR-0006 §5): the default is NO STUN.** The device
/// and browser share a LAN, so host candidates are sufficient and lowest-latency;
/// STUN would add a public round-trip and leak the public IP via a server-reflexive
/// candidate that is useless on-LAN. **TURN is also out of scope** — there is no
/// TURN field and none is wired. An explicit STUN URI remains possible via config
/// for a future non-LAN experiment, but it is never a default and never shipped on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StunConfig {
    server: Option<String>,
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
pub use live::{IceConnState, WebrtcConsumer, WebrtcConsumerError, WEBRTC_ELEMENT_NAMES};

#[cfg(feature = "webrtc")]
mod live {
    use std::sync::Arc;

    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;
    use gstreamer_sdp as gst_sdp;
    use gstreamer_webrtc as gst_webrtc;
    use parking_lot::Mutex;

    use super::{IceCandidate, StunConfig};
    use crate::preview::framing::AccessUnit;
    use crate::preview::webrtc::apply::{admit, Applies, OfferDelivery, OfferFailure};

    /// The names the consumer's `webrtcbin` sub-pipeline elements carry, so a test
    /// can assert attach (all present) and detach (all gone) by introspection.
    pub const WEBRTC_ELEMENT_NAMES: [&str; 4] = [
        "webrtc_appsrc",
        "webrtc_inparse",
        "webrtc_pay",
        "webrtc_bin",
    ];

    /// The terminal ICE connection outcomes the session driver acts on: media is
    /// flowing ([`Connected`](IceConnState::Connected)) or the transport failed
    /// ([`Failed`](IceConnState::Failed)). Intermediate states are not surfaced.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum IceConnState {
        Connected,
        Failed,
    }

    /// A failure building or driving the live `webrtcbin` consumer.
    #[derive(Debug, Clone, thiserror::Error)]
    pub enum WebrtcConsumerError {
        /// A required GStreamer element (notably `webrtcbin`) is not installed.
        #[error("required GStreamer element '{0}' is not installed")]
        MissingElement(String),
        /// A GStreamer build/link/state operation failed.
        #[error("webrtc consumer: {0}")]
        Gst(String),
        /// [`QUARANTINE_LIMIT`](crate::preview::webrtc::QUARANTINE_LIMIT) earlier
        /// graphs still wait for an offer apply to settle, so no new `webrtcbin`
        /// is built.
        #[error("{0} WebRTC preview graphs still wait for webrtcbin to settle an offer")]
        Quarantined(usize),
    }

    impl From<crate::graph::GraphError> for WebrtcConsumerError {
        fn from(error: crate::graph::GraphError) -> Self {
            Self::Gst(error.to_string())
        }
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
    /// `Null`, removing every `webrtcbin` element from the running graph, once
    /// every offer apply it started has settled. It waits at most one second for
    /// that; past it the graph stays PLAYING in quarantine and reaches `Null` when
    /// its last apply settles.
    pub struct WebrtcConsumer {
        pipeline: gst::Pipeline,
        appsrc: gst_app::AppSrc,
        webrtcbin: gst::Element,
        handlers: Mutex<Vec<gst::glib::SignalHandlerId>>,
        offer: Mutex<Option<gst::Promise>>,
        applies: Arc<Applies>,
    }

    impl WebrtcConsumer {
        /// Build and start the consumer's sub-pipeline, applying the STUN config.
        ///
        /// # Errors
        /// [`WebrtcConsumerError::MissingElement`] when `webrtcbin` (or another
        /// element) is absent; [`WebrtcConsumerError::Gst`] on a build/link/state
        /// failure; [`WebrtcConsumerError::Quarantined`] while
        /// [`QUARANTINE_LIMIT`](crate::preview::webrtc::QUARANTINE_LIMIT) earlier
        /// graphs wait for an apply to settle.
        pub fn attach(stun: &StunConfig) -> Result<Self, WebrtcConsumerError> {
            use crate::graph::properties::CheckedPropertyExt;
            admit().map_err(WebrtcConsumerError::Quarantined)?;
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
            appsrc.set_property_checked("do-timestamp", true)?;

            let inparse = make("h264parse", WEBRTC_ELEMENT_NAMES[1])?;
            let pay = make("rtph264pay", WEBRTC_ELEMENT_NAMES[2])?;
            pay.set_property_from_str_checked("config-interval", "-1")?;
            pay.set_property_checked("pt", 96u32)?;
            let rtpcaps = make("capsfilter", "webrtc_rtpcaps")?;
            rtpcaps.set_property_checked(
                "caps",
                gst::Caps::builder("application/x-rtp")
                    .field("media", "video")
                    .field("encoding-name", "H264")
                    .field("payload", 96i32)
                    .field("clock-rate", 90000i32)
                    .build(),
            )?;
            let webrtcbin = make("webrtcbin", WEBRTC_ELEMENT_NAMES[3])?;
            webrtcbin.set_property_from_str_checked("bundle-policy", "max-bundle")?;
            if let Some(uri) = stun.server_uri() {
                webrtcbin.set_property_checked("stun-server", uri)?;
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
                handlers: Mutex::new(Vec::new()),
                offer: Mutex::new(None),
                applies: Arc::default(),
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

        /// Fire `on_ready` when `webrtcbin` signals it needs negotiation (its
        /// transceivers are set up and it is ready to produce the offer). Driving
        /// `create_offer` from this callback is more robust than calling it eagerly,
        /// since the sink pad caps have resolved by the time it fires.
        pub fn on_negotiation_needed<F>(&self, on_ready: F)
        where
            F: Fn() + Send + Sync + 'static,
        {
            let handler = self
                .webrtcbin
                .connect("on-negotiation-needed", false, move |_| {
                    on_ready();
                    None
                });
            self.handlers.lock().push(handler);
        }

        /// Ask `webrtcbin` for an offer (cerastream is the offerer), set it as the
        /// local description, and report to `on_offer` once `webrtcbin` settled
        /// applying it: the offer SDP, or an [`OfferFailure`] when no offer was
        /// created or applied. This is the standard
        /// `create-offer → set-local-description` media-producer flow; the replies
        /// fire on a GStreamer thread, so `on_offer` runs off the caller. A new
        /// request interrupts a previous one whose offer is not created yet, which
        /// then reports nothing; an offer already being applied still reports.
        pub fn create_offer<F>(&self, on_offer: F)
        where
            F: FnOnce(Result<String, OfferFailure>) + Send + 'static,
        {
            let webrtcbin = self.webrtcbin.downgrade();
            let applies = Arc::clone(&self.applies);
            let promise = gst::Promise::with_change_func(move |reply| {
                let offer = match reply {
                    Err(gst::PromiseError::Interrupted) => return,
                    Ok(Some(reply)) => reply
                        .value("offer")
                        .ok()
                        .and_then(|v| v.get::<gst_webrtc::WebRTCSessionDescription>().ok()),
                    _ => None,
                };
                let Some((offer, sdp)) =
                    offer.and_then(|offer| offer.sdp().as_text().ok().map(|sdp| (offer, sdp)))
                else {
                    on_offer(Err(OfferFailure::NotCreated));
                    return;
                };
                let Some(webrtcbin) = webrtcbin.upgrade() else {
                    return;
                };
                let Some(apply) = applies.begin() else {
                    return;
                };
                let delivery = OfferDelivery::new(on_offer, sdp, apply);
                let applied = gst::Promise::with_change_func(move |reply| delivery.settle(reply));
                webrtcbin.emit_by_name::<()>("set-local-description", &[&offer, &applied]);
            });
            // Interrupt outside the lock: cancellation invokes the change callback.
            let previous = self.offer.lock().replace(promise.clone());
            if let Some(previous) = previous {
                previous.interrupt();
            }
            self.webrtcbin
                .emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
        }

        /// Forward every locally gathered ICE candidate to `on_ice`. Under the
        /// host-only default these are raw `typ host` candidates (no STUN).
        pub fn on_local_ice<F>(&self, on_ice: F)
        where
            F: Fn(IceCandidate) + Send + Sync + 'static,
        {
            let handler = self
                .webrtcbin
                .connect("on-ice-candidate", false, move |values| {
                    let mline = values[1].get::<u32>().unwrap_or(0);
                    let candidate = values[2].get::<String>().unwrap_or_default();
                    if !candidate.is_empty() {
                        on_ice(IceCandidate::new(mline, candidate));
                    }
                    None
                });
            self.handlers.lock().push(handler);
        }

        /// Report the terminal ICE connection outcome (connected/completed → media
        /// flowing; failed → tear down) to `on_state` as `webrtcbin`'s
        /// `ice-connection-state` transitions.
        pub fn on_ice_state<F>(&self, on_state: F)
        where
            F: Fn(IceConnState) + Send + Sync + 'static,
        {
            let handler =
                self.webrtcbin
                    .connect_notify(Some("ice-connection-state"), move |bin, _| {
                        match bin.property::<gst_webrtc::WebRTCICEConnectionState>(
                            "ice-connection-state",
                        ) {
                            gst_webrtc::WebRTCICEConnectionState::Connected
                            | gst_webrtc::WebRTCICEConnectionState::Completed => {
                                on_state(IceConnState::Connected);
                            }
                            gst_webrtc::WebRTCICEConnectionState::Failed => {
                                on_state(IceConnState::Failed);
                            }
                            _ => {}
                        }
                    });
            self.handlers.lock().push(handler);
        }

        /// Tear the consumer down, exactly as dropping it does: its graph reaches
        /// `Null` now, or from quarantine once its outstanding offer apply settles.
        pub fn detach(self) {
            drop(self);
        }
    }

    impl Drop for WebrtcConsumer {
        fn drop(&mut self) {
            for handler in self.handlers.get_mut().drain(..) {
                self.webrtcbin.disconnect(handler);
            }
            if let Some(promise) = self.offer.get_mut().take() {
                promise.interrupt();
            }
            self.applies.release(&self.pipeline);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_defaults_to_host_only_no_server_and_turn_is_absent() {
        assert_eq!(StunConfig::default().server_uri(), None);
        assert_eq!(StunConfig::disabled(), StunConfig::default());
        assert_eq!(
            StunConfig::new("stun://t:1").server_uri(),
            Some("stun://t:1")
        );
    }
}
