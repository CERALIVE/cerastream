//! The connection a live change hands from the graph it retires to the one it starts.
//!
//! Closing it costs every viewer the receiver's latency: a receiver drops what it has not
//! played yet when its sender says goodbye. It may also refuse the next connection while it
//! still holds the old one. A stream that ends closes its connection as part of its release.

use std::sync::Arc;
use std::time::Duration;

use cerastream_core::config::RelayProtocol;
use cerastream_core::graph::SourceKind;
use cerastream_ipc::messages::StartParams;
use cerastream_transport::{Transport, TransportConfig};
use parking_lot::Mutex;

use super::capture::{capture_intent_from_pipeline, network_leg};
use super::encode::video_codec_label;
use super::hardware::{platform_profile, resolve_video_codec};
use super::teardown::{drain_send_buffer, DRAIN_SEND_BUFFER_MS};
use super::{Engine, Session};

/// A graph's connection, with what the next graph must share to go on with it.
pub(super) struct Link {
    transport: Arc<dyn Transport>,
    timeline: super::mux_timeline::Timeline,
    accepted: Arc<Mutex<super::mux_continuity::Accepted>>,
    gap: bool,
    cfg: TransportConfig,
    protocol: RelayProtocol,
    codec: String,
    network: Option<SourceKind>,
}

impl Link {
    pub(super) fn of(session: &Session) -> Self {
        Self {
            transport: Arc::clone(&session.transport),
            timeline: session.egress.timeline.clone(),
            accepted: Arc::clone(&session.egress.accepted),
            gap: session.egress.ring.gap_at_handover()
                || session.spool.as_ref().is_some_and(|s| s.gap_at_handover()),
            cfg: session.transport_cfg.clone(),
            protocol: session.relay_protocol,
            codec: session.encode_codec.clone(),
            network: network_source(&session.active_profile),
        }
    }

    fn fits(&self, session: &Session) -> bool {
        self.cfg == session.transport_cfg
            && self.protocol == session.relay_protocol
            && self.codec == session.encode_codec
            && self.network == network_source(&session.active_profile)
    }

    /// What the old graph sent last still goes out.
    fn close(self) {
        drain_send_buffer(
            self.transport.as_ref(),
            Duration::from_millis(DRAIN_SEND_BUFFER_MS),
        );
        self.transport.stop();
    }
}

/// A network source brings its own sound, so the sound in the stream changes with it.
fn network_source(pipeline: &str) -> Option<SourceKind> {
    let intent = capture_intent_from_pipeline(pipeline).ok()?;
    network_leg(intent).map(|(source, _)| source)
}

/// Where the connection waits while no graph has it. The change in flight owns this, so a
/// connection nothing goes on with closes with the change at the latest.
#[derive(Clone, Default)]
pub(super) struct KeptLink(Arc<Mutex<Option<Link>>>);

impl KeptLink {
    /// Keep the connection of a released graph.
    pub(super) fn keep(&self, link: Link) {
        *self.0.lock() = Some(link);
    }

    /// Whether `session` goes on with the connection. If not, it needs one of its own, and
    /// the old one is closed first.
    pub(super) fn hand_over(&self, session: &mut Session) -> bool {
        let Some(link) = self.0.lock().take() else {
            return false;
        };
        if !link.fits(session) || link.transport.stats().is_err() {
            link.close();
            return false;
        }
        session.transport = link.transport;
        session.egress.timeline = link.timeline;
        session.egress.accepted = link.accepted;
        let phase = session.egress.accepted.lock().handover();
        phase.install(&session.program_sink);
        if link.gap {
            session.egress.ring.inherit_gap();
        }
        if session.encoder.is_none() {
            // Passthrough paces at what libsrt measures of the camera, not at a rate from before.
            session.transport.set_input_rate_floor(0);
        }
        cerastream_core::jlog!(Info, "live change: going on with the open connection");
        true
    }

    pub(super) fn close(&self) {
        let link = self.0.lock().take();
        if let Some(link) = link {
            link.close();
        }
    }
}

impl Engine {
    /// Where the connection waits during a change from `session` to `next`. `None` if the
    /// receiver has to get a new one: it cannot follow another codec within one stream.
    pub(super) fn kept_link(
        &self,
        session: Option<&Session>,
        next: &StartParams,
    ) -> Option<KeptLink> {
        let session = session?;
        let codec = resolve_video_codec(next.codec, platform_profile(self.platform)).ok()?;
        (session.encode_codec == video_codec_label(codec)
            && network_source(&session.active_profile) == network_source(&next.pipeline))
        .then(KeptLink::default)
    }
}
