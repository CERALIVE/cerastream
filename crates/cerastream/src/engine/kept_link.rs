//! The connection a live change hands from the graph it retires to the one it starts.
//!
//! Closing it costs every viewer the receiver's latency: a receiver drops what it has not
//! played yet when its sender says goodbye. It may also refuse the next connection while it
//! still holds the old one. A stream that ends closes its connection as part of its release.
//!
//! A lost connection is not handed over, but the outage is: the next graph goes on with the
//! retries that are left.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use cerastream_core::config::RelayProtocol;
use cerastream_core::graph::SourceKind;
use cerastream_ipc::messages::StartParams;
use cerastream_transport::reconnect::{reason_is_permanent, ReconnectEpisode, ReconnectState};
use cerastream_transport::{Transport, TransportConfig, TransportError};
use parking_lot::Mutex;

use super::capture::{capture_intent_from_pipeline, network_leg};
use super::encode::video_codec_label;
use super::hardware::{platform_profile, resolve_video_codec};
use super::teardown::{drain_send_buffer, DRAIN_SEND_BUFFER_MS};
use super::{reconnect_reject_reason, Engine, Session};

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

/// Whether a dial can have failed with `error` because of the uplink. The egress worker
/// tries exactly those again.
pub(super) fn is_outage(error: &TransportError) -> bool {
    !matches!(error, TransportError::ReconnectCancelled)
        && !reason_is_permanent(reconnect_reject_reason(error))
}

/// The uplink as the last graph of a change left it.
#[derive(Clone, Copy)]
struct Uplink {
    /// The graph had lost its connection. Otherwise a dial may still work.
    lost: bool,
    /// Unlike exhaustion, a permanent refusal leaves the schedule inactive, not Failed.
    refused: bool,
    /// The retries so far.
    episode: ReconnectEpisode,
}

impl Uplink {
    /// `session` starts without a connection, and its egress worker goes on with the retries.
    fn carry_on(self, session: &mut Session) {
        session.reconnect = self.episode;
        session.egress.down.store(true, Ordering::Release);
        if self.refused {
            session.egress.terminal.store(true, Ordering::Release);
            return;
        }
        session.reconnect_request.store(true, Ordering::Release);
        cerastream_core::jlog!(
            Info,
            "live change: the uplink is down; going on with its reconnect"
        );
    }
}

/// What the change in flight knows of the uplink. Nothing until one of its graphs had a
/// connection that worked, or lost one. Every graph of a change has the same destination, so
/// from then on a dial that fails says nothing about the new settings.
#[derive(Clone, Default)]
pub(super) struct KnownUplink(Arc<Mutex<Option<Uplink>>>);

impl KnownUplink {
    /// From a graph whose egress worker has ended. `up` and `episode` are from before that.
    pub(super) fn learn(&self, session: &Session, up: bool, episode: ReconnectEpisode) {
        let lost = !up && session.egress.down.load(Ordering::Acquire);
        // If retries were open but nothing is lost, the last one has just succeeded.
        if up || lost || episode.is_active() {
            let refused = session.egress.terminal.load(Ordering::Acquire)
                && episode.state() != ReconnectState::Failed;
            *self.0.lock() = Some(Uplink {
                lost,
                refused,
                episode,
            });
        }
    }

    /// Whether `session` goes on with an outage. While retries are left it must not dial.
    pub(super) fn hand_over(&self, session: &mut Session) -> bool {
        let known = *self.0.lock();
        let retried = known.filter(|own| own.lost && own.episode.state() != ReconnectState::Failed);
        if let Some(uplink) = retried {
            uplink.carry_on(session);
        }
        retried.is_some()
    }

    /// What `session` makes of its own dial. If the uplink failed it, the retries follow.
    pub(super) fn settle(
        &self,
        session: &mut Session,
        dialled: Result<(), TransportError>,
    ) -> Result<(), TransportError> {
        let known = *self.0.lock();
        match (dialled, known) {
            (Err(error), Some(uplink)) if is_outage(&error) => {
                uplink.carry_on(session);
                Ok(())
            }
            (dialled, _) => dialled,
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
