//! The preview WebSocket server (ADR-0002 §5, Task 27). cerastream serves the
//! WebCodecs/MSE preview channel directly: a client connects, sends a `start`
//! request naming its tier, then receives a single `codec-config` message
//! followed by a **keyframe-first** access-unit stream (binary). Production
//! audio levels travel over IPC.
//!
//! Many clients share one [`broadcast`] of [`PreviewEvent`]s — one encode leg,
//! N consumers. The first consumer activates the leg via [`LegControl`]; the last
//! to leave returns it to idle (zero idle cost).

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex as SyncMutex;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Mutex, Semaphore};
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite::tungstenite::{http::StatusCode, Error as WsError, Message};

use super::config_cache::ConfigCache;
use super::framing::timeline::Timeline;
use super::framing::{encode_au_frame, AccessUnit, CodecConfig};
use super::leg_control::PreviewCapture;
use super::leg_control::{LegControl, NoopLeg, PreviewActivation, PreviewSourceFailure};
use super::levels::AudioLevel;
use super::session::{LegState, PreviewTier, SessionRegistry};
use super::teardown::{PreviewShared, PreviewTimings};
#[cfg(feature = "webrtc")]
use super::webrtc::ws::{self, SessionEnd};
use super::webrtc::{RemoteSessionManager, StunConfig};
use futures_util::stream::{SplitSink, SplitStream};
use tokio_tungstenite::WebSocketStream;

/// The split halves of one accepted preview WebSocket, shared by all tiers.
pub(crate) type WsWrite<S> = SplitSink<WebSocketStream<S>, Message>;
pub(crate) type WsRead<S> = SplitStream<WebSocketStream<S>>;

/// A timed-out sink may hold a partial frame. Drop it without further writes.
pub(super) async fn write_with_deadline(
    write: impl std::future::Future<Output = Result<(), WsError>>,
) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), write).await,
        Ok(Ok(()))
    )
}

/// Default fan-out buffer. A consumer that falls this far behind is lagged and
/// silently skipped — preview tolerates dropped frames (leaky semantics).
const BROADCAST_CAPACITY: usize = 256;

// Inbound traffic is start JSON, SDP answers and trickled ICE. Codec config
// and encoded media travel in the opposite direction.
const MAX_CLIENT_MESSAGE: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 16;

/// The authenticated proxy makes a fresh server-side dial, never a browser upgrade.
struct ProxyHandshake;

impl Callback for ProxyHandshake {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        if request.headers().contains_key("origin") {
            let mut refused = ErrorResponse::new(None);
            *refused.status_mut() = StatusCode::FORBIDDEN;
            return Err(refused);
        }
        Ok(response)
    }
}

struct MseConsumer(Arc<dyn LegControl>);

impl Drop for MseConsumer {
    fn drop(&mut self) {
        self.0.mse_consumer_stopped();
    }
}

/// The port the local preview WebSocket server should bind, or `None` when the
/// bind is disabled. Preview is off when config disables it (`enabled = false`)
/// or gives no usable port (`None`/`0`), so `run.rs` opens no listener then.
#[must_use]
pub fn preview_bind_port(enabled: bool, port: Option<u16>) -> Option<u16> {
    if !enabled {
        return None;
    }
    match port {
        Some(p) if p != 0 => Some(p),
        _ => None,
    }
}

/// One item on the shared preview bus.
#[derive(Debug, Clone)]
pub enum PreviewEvent {
    /// Explicit decoder init (MSE init segment, or a pre-built WebCodecs config).
    Config(CodecConfig),
    /// An encoded Annex-B access unit for the WebCodecs tier.
    Au(AccessUnit),
    /// A fragmented-MP4 media segment (`moof`+`mdat`) for the MSE tier.
    MseSegment(Vec<u8>),
    /// A per-channel audio level sample.
    Level(AudioLevel),
    /// The live preview source died AFTER it was already producing (an async
    /// pipeline error). Rendered to every connected consumer as the same
    /// `preview-error` frame activation uses, so a mid-stream death is a typed
    /// state instead of a feed that silently stops.
    SourceFailed(PreviewSourceFailure),
}

impl CodecConfig {
    fn matches_tier(&self, tier: PreviewTier) -> bool {
        matches!(
            (self, tier),
            (CodecConfig::WebCodecs { .. }, PreviewTier::WebCodecs)
                | (CodecConfig::Mse { .. }, PreviewTier::Mse)
        )
    }
}

/// The preview WebSocket server. Construct, hand out [`PreviewServer::publisher`]
/// to the encode leg, then [`PreviewServer::serve`] a bound listener.
pub struct PreviewServer {
    connections: Arc<Semaphore>,
    tx: broadcast::Sender<PreviewEvent>,
    fixed_size: Option<(u32, u32)>,
    leg: Arc<dyn LegControl>,
    registry: Arc<Mutex<SessionRegistry>>,
    shared: Arc<SyncMutex<PreviewShared>>,
    timings: PreviewTimings,
    /// The authoritative WebRTC remote-session registry (ADR-0006 §4): concurrent
    /// cap + per-session signaling FSM, shared across all preview-WS connections so
    /// the cap holds device-wide. The dormant JSON-RPC path keeps its own manager.
    remote_preview: Arc<SyncMutex<RemoteSessionManager>>,
    /// STUN config handed to each session's `webrtcbin`; host-only by default.
    stun: StunConfig,
    config_cache: Arc<SyncMutex<ConfigCache>>,
}

impl PreviewServer {
    /// A server whose preview encode is `coded_width`×`coded_height`, with no leg
    /// control (sessions are tracked but nothing is toggled).
    #[must_use]
    pub fn new(coded_width: u32, coded_height: u32) -> Self {
        Self::with_leg(coded_width, coded_height, Arc::new(NoopLeg))
    }

    /// As [`PreviewServer::new`], wiring leg activation to session lifecycle.
    #[must_use]
    pub fn with_leg(coded_width: u32, coded_height: u32, leg: Arc<dyn LegControl>) -> Self {
        Self {
            fixed_size: Some((coded_width, coded_height)),
            ..Self::from_leg(leg)
        }
    }

    /// The running encoder publishes its current decoder configuration at
    /// random access points. Never replay the previous graph's cached init.
    #[must_use]
    pub fn from_leg(leg: Arc<dyn LegControl>) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            tx,
            fixed_size: None,
            leg,
            registry: Arc::new(Mutex::new(SessionRegistry::new())),
            shared: Arc::new(SyncMutex::new(PreviewShared::default())),
            timings: PreviewTimings::default(),
            remote_preview: Arc::new(SyncMutex::new(RemoteSessionManager::new())),
            stun: StunConfig::default(),
            config_cache: Arc::new(SyncMutex::new(ConfigCache::default())),
        }
    }

    /// Override the ping/pong/teardown timings — production keeps the defaults;
    /// tests inject short values to exercise eviction and teardown deterministically.
    #[must_use]
    pub fn with_timings(mut self, timings: PreviewTimings) -> Self {
        self.timings = timings;
        self
    }

    /// Set the WebRTC remote-session cap and STUN config (`run.rs` passes the values
    /// resolved from `[preview]`); tests inject a small cap to exercise the rejection.
    #[must_use]
    pub fn with_remote_preview(mut self, max_sessions: usize, stun: StunConfig) -> Self {
        self.remote_preview = Arc::new(SyncMutex::new(RemoteSessionManager::with_capacity(
            max_sessions.max(1),
        )));
        self.stun = stun;
        self
    }

    /// A publisher handle for the encode leg (or a test) to push events onto the
    /// shared bus. Cloneable; every connected consumer receives every event.
    #[must_use]
    pub fn publisher(&self) -> broadcast::Sender<PreviewEvent> {
        self.tx.clone()
    }

    /// Keep the bound listener until shutdown. An accept failure does not
    /// unbind it, and the engine publishes the bind result only once.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            let (stream, _peer) = accept_next(|| listener.accept()).await;
            // Count even pending upgrades. Never queue an open socket for a slot.
            let Ok(slot) = Arc::clone(&self.connections).try_acquire_owned() else {
                continue;
            };
            let server = Arc::clone(&self);
            tokio::spawn(async move {
                let _slot = slot;
                let _ = server.handle_conn(stream).await;
            });
        }
    }

    async fn handle_conn<S>(self: Arc<Self>, stream: S) -> Result<(), ()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_CLIENT_MESSAGE))
            .max_frame_size(Some(MAX_CLIENT_MESSAGE));
        let upgrade =
            tokio_tungstenite::accept_hdr_async_with_config(stream, ProxyHandshake, Some(config));
        let ws = tokio::time::timeout_at(deadline, upgrade)
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        let (mut write, mut read) = ws.split();

        let (tier, input_id, capture) = tokio::time::timeout_at(deadline, read_start(&mut read))
            .await
            .map_err(|_| ())?
            .ok_or(())?;

        // A build without the `webrtc` feature cannot serve the WebRTC tier. SAY
        // SO before closing: a bare close is indistinguishable from a dropped
        // connection, so a client that gets only silence retries the same dead
        // rung ("Reconnecting… (attempt N)") instead of descending to MSE.
        #[cfg(not(feature = "webrtc"))]
        if tier == PreviewTier::Webrtc {
            let frame =
                super::webrtc::failed_frame(None, super::webrtc::PreviewFailureReason::Unsupported);
            write_with_deadline(write.send(Message::text(frame))).await;
            return Ok(());
        }

        // A fresh `input_id` updates the applied source; a reconnect that omits it
        // reuses the stored value so the same device resumes. The leg stays
        // activated across the whole `leg_active` span (which the teardown debounce
        // extends), so a re-dial WITHIN the debounce window does NOT re-activate —
        // it keeps the still-warm pipeline. We (re)activate only from a truly-idle
        // leg or when the applied source actually changed.
        let (applied, activate) = {
            let mut shared = self.shared.lock();
            let source_changed = match input_id {
                Some(id) => {
                    let changed = shared.last_input_id.as_deref() != Some(id.as_str());
                    shared.last_input_id = Some(id);
                    changed
                }
                None => false,
            };
            shared.teardown.cancel();
            let activate = !shared.leg_active || source_changed;
            shared.leg_active = true;
            (shared.last_input_id.clone(), activate)
        };

        let session_id = {
            let mut reg = self.registry.lock().await;
            reg.start(tier)
        };

        // Subscribe BEFORE activating. A leg publishes its `Config` as soon as it
        // starts producing, and `broadcast` drops anything sent before this
        // receiver exists — subscribing after `activate` raced the very config this
        // connection needs, which is why a COLD start failed intermittently.
        let rx = self.tx.subscribe();
        let _mse_consumer = if tier == PreviewTier::Mse {
            let leg = Arc::clone(&self.leg);
            // Construct the guard inside the blocking task so cancellation cannot
            // strand demand between incrementing it and installing the guard.
            tokio::task::spawn_blocking(move || {
                leg.mse_consumer_started();
                MseConsumer(leg)
            })
            .await
            .ok()
        } else {
            None
        };
        let opened = self.open_consumer(tier, applied, activate, capture).await;

        // WebRTC runs its own offer/answer + trickle-ICE signaling loop over this
        // same WS (ADR-0006 §2) instead of the media render loop; it shares the leg
        // activated above so its `webrtcbin` taps the one encode leg (no 2nd encode).
        #[cfg(feature = "webrtc")]
        if tier == PreviewTier::Webrtc {
            self.serve_webrtc(&mut write, &mut read, rx, &session_id, opened.err())
                .await;
            return Ok(());
        }

        self.serve_media(write, read, rx, tier, opened).await;
        self.finish_session(&session_id).await;
        Ok(())
    }

    async fn serve_media<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        mut write: WsWrite<S>,
        mut read: WsRead<S>,
        mut rx: broadcast::Receiver<PreviewEvent>,
        tier: PreviewTier,
        opened: Result<Option<CodecConfig>, PreviewSourceFailure>,
    ) {
        let (mut sent_config, mut reported) = match opened {
            Ok(Some(cfg)) => {
                if !write_with_deadline(write.send(Message::text(cfg.to_json()))).await {
                    return;
                }
                (Some(cfg), false)
            }
            Err(reason) => {
                if !write_with_deadline(write.send(Message::text(reason.to_json()))).await {
                    return;
                }
                (None, true)
            }
            Ok(None) => (None, false),
        };
        let mut seen_keyframe = false;
        let mut timeline = Timeline::default();
        let mut missed_config = false;
        let mut level_seq = 0u64;

        // Server-issued liveness ping: a healthy viewer is application-silent after
        // `start`, so a dead/stale peer is caught by a missed pong deadline (never
        // by inbound inactivity). The first tick fires immediately (a harmless early
        // ping); the deadline is re-armed on every pong.
        let mut ping = tokio::time::interval(self.timings.ping_interval);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_pong = Instant::now();
        let mut ping_seq = 0u64;
        let init_deadline = tokio::time::sleep(self.timings.init_deadline);
        tokio::pin!(init_deadline);

        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        Ok(ev) => {
                            if missed_config {
                                match &ev {
                                    PreviewEvent::Config(cfg) if cfg.matches_tier(tier) => missed_config = false,
                                    PreviewEvent::Au(_) | PreviewEvent::MseSegment(_) => continue,
                                    _ => {}
                                }
                            }
                            let outgoing = self.render(
                                &ev, tier, &mut sent_config, &mut seen_keyframe, &mut level_seq, &mut timeline,
                            );
                            for msg in outgoing {
                                if !write_with_deadline(write.send(msg)).await {
                                    return;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            seen_keyframe = false;
                            // A resize may have fallen out of the queue.
                            missed_config = self.fixed_size.is_none();
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                incoming = read.next() => {
                    match incoming {
                        Some(Ok(Message::Ping(p))) => {
                            if !write_with_deadline(write.send(Message::Pong(p))).await {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            last_pong = Instant::now();
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        Some(Ok(_)) => {}
                    }
                }
                // A tier still without its decoder init here renders nothing and,
                // before this, said nothing either. Report it so the ladder can
                // descend instead of the client waiting on "Connecting…" forever.
                _ = &mut init_deadline, if sent_config.is_none() && !reported => {
                    reported = true;
                    let frame = PreviewSourceFailure::PipelineFailed.to_json();
                    if !write_with_deadline(write.send(Message::text(frame))).await {
                        break;
                    }
                }
                _ = ping.tick() => {
                    ping_seq += 1;
                    if last_pong.elapsed() > self.timings.pong_deadline
                        || !write_with_deadline(write.send(Message::Ping(ping_seq.to_be_bytes().to_vec().into()))).await
                    {
                        break;
                    }
                }
            }
        }
    }

    /// Bring up the leg and return any decoder init to replay or a typed source
    /// failure. The caller decides how to release demand before reporting failure.
    ///
    /// Activation may build and start a standalone idle-preview pipeline (Todo 58)
    /// — a blocking gst operation — so it runs OFF the tokio worker and outside the
    /// registry lock, keeping every other preview connection answerable.
    ///
    /// The caller MUST have subscribed to the bus before calling this: a leg
    /// publishes its `Config` as soon as it starts producing, and `broadcast` drops
    /// anything sent before the receiver exists.
    async fn open_consumer(
        self: &Arc<Self>,
        tier: PreviewTier,
        applied: Option<String>,
        activate: bool,
        capture: PreviewCapture,
    ) -> Result<Option<CodecConfig>, PreviewSourceFailure> {
        if activate {
            self.config_cache.lock().clear();
        }
        let leg = Arc::clone(&self.leg);
        let opened = tokio::task::spawn_blocking(move || {
            leg.open_preview(applied.as_deref(), capture, activate)
        })
        .await
        .unwrap_or(Some(PreviewActivation::Failed(
            PreviewSourceFailure::PipelineFailed,
        )));
        let Some(opened) = opened else {
            // Warm rejoin: the running leg already published its config and will
            // not publish another, so replay it or this consumer is served nothing.
            return Ok(self.config_cache.lock().take_for(tier));
        };
        if !activate {
            self.config_cache.lock().clear();
        }
        match opened {
            PreviewActivation::Failed(reason) => {
                // Un-latch: a same-source re-dial (the ladder's descend, inside the
                // teardown debounce) would otherwise skip activation and be served
                // SILENCE instead of this reason — the endless "Connecting…".
                self.shared.lock().leg_active = false;
                Err(reason)
            }
            // An already-running publisher never republishes its init, so the
            // activation carries it ([`PreviewActivation::Resumed`]). Cache it too,
            // so consumers joining this same span are opened as well.
            PreviewActivation::Resumed(Some(cfg)) if self.fixed_size.is_some() => {
                self.config_cache.lock().record(&cfg);
                Ok(cfg.matches_tier(tier).then_some(cfg))
            }
            _ => Ok(None),
        }
    }

    /// Drive WebRTC media, then release demand before any terminal socket write.
    #[cfg(feature = "webrtc")]
    async fn serve_webrtc<S>(
        self: &Arc<Self>,
        write: &mut WsWrite<S>,
        read: &mut WsRead<S>,
        mut rx: broadcast::Receiver<PreviewEvent>,
        session_id: &super::session::SessionId,
        activation_failure: Option<PreviewSourceFailure>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let end = match activation_failure {
            Some(reason) => SessionEnd::SourceFailed(reason),
            None => {
                ws::run_session(
                    write,
                    read,
                    Arc::clone(&self.remote_preview),
                    self.stun.clone(),
                    &mut rx,
                )
                .await
            }
        };
        drop(rx);
        self.finish_session(session_id).await;
        match end {
            SessionEnd::SourceFailed(reason) => {
                // A bare close masks a typed source failure as a generic reconnect.
                if write_with_deadline(write.send(Message::text(reason.to_json()))).await {
                    ws::drive_failed_control(write, read, self.timings).await;
                }
            }
            SessionEnd::NotifyAndDisconnect(message) => {
                write_with_deadline(write.send(message)).await;
            }
            SessionEnd::Close => {
                write_with_deadline(write.close()).await;
            }
            SessionEnd::Disconnected => {}
        }
    }

    /// Release a connection's shared-leg session slot and, if it was the last
    /// consumer, schedule the debounced idle teardown. Shared by every tier.
    async fn finish_session(self: &Arc<Self>, session_id: &super::session::SessionId) {
        let now_idle = {
            let mut reg = self.registry.lock().await;
            reg.stop(session_id);
            reg.leg_state() == LegState::Idle
        };
        if now_idle {
            Arc::clone(self).schedule_idle_teardown();
        }
    }

    /// The last consumer left: tear the idle pipeline to NULL after the short
    /// debounce, unless an instant re-dial cancels or supersedes this teardown. The
    /// 30 s "stopped watching" grace lives in the CLIENT — the engine keeps NO
    /// stacked server-side grace (Todo 10 item 5: single-owner teardown).
    fn schedule_idle_teardown(self: Arc<Self>) {
        let token = self.shared.lock().teardown.schedule();
        let debounce = self.timings.teardown_debounce;
        tokio::spawn(async move {
            tokio::time::sleep(debounce).await;
            let fire = {
                let still_idle = {
                    let reg = self.registry.lock().await;
                    reg.leg_state() == LegState::Idle
                };
                let mut shared = self.shared.lock();
                if still_idle && shared.teardown.should_fire(token) {
                    shared.teardown.fired(token);
                    shared.leg_active = false;
                    self.config_cache.lock().clear();
                    true
                } else {
                    false
                }
            };
            if fire {
                let leg = Arc::clone(&self.leg);
                let _ = tokio::task::spawn_blocking(move || leg.deactivate()).await;
            }
        });
    }

    /// Translate one bus event into the WebSocket messages a consumer at `tier`
    /// should receive, enforcing config-first and keyframe-first ordering.
    fn render(
        &self,
        event: &PreviewEvent,
        tier: PreviewTier,
        sent_config: &mut Option<CodecConfig>,
        seen_keyframe: &mut bool,
        level_seq: &mut u64,
        timeline: &mut Timeline,
    ) -> Vec<Message> {
        if let (Some(_), PreviewEvent::Config(cfg)) = (self.fixed_size, event) {
            self.config_cache.lock().record(cfg);
        }
        match event {
            PreviewEvent::Config(cfg) if cfg.matches_tier(tier) => {
                if sent_config
                    .as_ref()
                    .is_some_and(|old| old.same_decoder(cfg))
                {
                    return Vec::new();
                }
                *sent_config = Some(cfg.clone());
                *seen_keyframe = false;
                *timeline = Timeline::default();
                vec![Message::text(cfg.decoder_json(self.fixed_size.is_none()))]
            }
            PreviewEvent::Config(_) => Vec::new(),
            PreviewEvent::Level(level) => {
                *level_seq += 1;
                vec![Message::text(level.to_json(*level_seq))]
            }
            // Annex-B access units feed the WebCodecs tier only; the MSE tier
            // renders from `MseSegment` instead (its wire format is raw fMP4).
            PreviewEvent::Au(au) if tier == PreviewTier::WebCodecs => {
                self.render_au(au, sent_config, seen_keyframe)
            }
            PreviewEvent::Au(_) => Vec::new(),
            // fMP4 media segments feed the MSE tier only, once its init segment
            // (a `Config`) has opened the browser `SourceBuffer`. They are sent
            // raw — the MSE client appends the bytes straight to the buffer.
            PreviewEvent::MseSegment(seg) if tier == PreviewTier::Mse && sent_config.is_some() => {
                if !*seen_keyframe
                    && self.fixed_size.is_none()
                    && !super::framing::starts_with_idr(seg)
                {
                    return Vec::new();
                }
                let mut bytes = seg.clone();
                if self.fixed_size.is_none() && timeline.stamp(&mut bytes).is_none() {
                    *seen_keyframe = false;
                    return vec![Message::text(
                        PreviewSourceFailure::PipelineFailed.to_json(),
                    )];
                }
                *seen_keyframe = true;
                vec![Message::binary(bytes)]
            }
            PreviewEvent::MseSegment(_) => Vec::new(),
            // Tier-independent: a dead source is control-channel news for every
            // consumer, in the same shape activation already failed with.
            PreviewEvent::SourceFailed(reason) => vec![Message::text(reason.to_json())],
        }
    }

    fn render_au(
        &self,
        au: &AccessUnit,
        sent_config: &mut Option<CodecConfig>,
        seen_keyframe: &mut bool,
    ) -> Vec<Message> {
        let mut out = Vec::new();
        if sent_config.is_none() {
            if !au.keyframe {
                return out;
            }
            let Some(cfg) = self
                .fixed_size
                .and_then(|(w, h)| CodecConfig::webcodecs_from_keyframe(&au.data, w, h))
            else {
                return out;
            };
            out.push(Message::text(cfg.to_json()));
            *sent_config = Some(cfg);
        }
        if !*seen_keyframe {
            if au.keyframe {
                *seen_keyframe = true;
            } else {
                return out;
            }
        }
        out.push(Message::binary(encode_au_frame(au)));
        out
    }
}

async fn accept_next<T, F: std::future::Future<Output = std::io::Result<T>>>(
    mut accept: impl FnMut() -> F,
) -> T {
    let mut delay = Duration::from_millis(50);
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(error) => {
                crate::jlog!(
                    Warning,
                    "preview accept failed: {error}; retrying in {delay:?}"
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
}

/// Read the opening `{ "action":"start", "tier":"webcodecs"|"mse", "input_id":? }`
/// request. A missing/invalid tier defaults to WebCodecs. The optional `input_id`
/// carries CeraUI's resolved capture-device id (matching `list-devices`); it is
/// additive — an old client that omits it just relies on the server's stored value.
async fn read_start<S>(read: &mut S) -> Option<(PreviewTier, Option<String>, PreviewCapture)>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(Ok(msg)) = read.next().await {
        match msg {
            Message::Text(text) => match parse_start(&text) {
                StartFrame::Start(tier, input_id, capture) => {
                    return Some((tier, input_id, capture))
                }
                StartFrame::NotStart => continue,
                StartFrame::Malformed => return None,
            },
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return None,
        }
    }
    None
}

/// The classification of one text frame against the `start` request grammar.
enum StartFrame {
    /// A `start` request with its tier and optional applied `input_id`.
    Start(PreviewTier, Option<String>, PreviewCapture),
    /// Valid JSON that is not a `start` — the caller keeps reading.
    NotStart,
    /// Unparseable JSON — the caller aborts the handshake.
    Malformed,
}

/// Parse one text frame against the `start` grammar. A missing/invalid tier
/// defaults to WebCodecs; a present, non-empty `input_id` is the applied device id.
fn parse_start(text: &str) -> StartFrame {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return StartFrame::Malformed;
    };
    if value.get("action").and_then(|a| a.as_str()) != Some("start") {
        return StartFrame::NotStart;
    }
    let tier = value
        .get("tier")
        .and_then(|t| t.as_str())
        .and_then(PreviewTier::parse)
        .unwrap_or(PreviewTier::WebCodecs);
    let input_id = value
        .get("input_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match serde_json::from_value(value) {
        Ok(capture) => StartFrame::Start(tier, input_id, capture),
        Err(_) => StartFrame::Malformed,
    }
}

#[cfg(all(test, feature = "webrtc"))]
#[path = "tests/server_tests.rs"]
mod webrtc_tests;

#[cfg(test)]
mod tests {
    use super::{parse_start, preview_bind_port, PreviewTier, StartFrame};

    #[tokio::test]
    async fn preview_bounds_pending_starts_and_reuses_a_released_slot() {
        use futures_util::{SinkExt, StreamExt};
        let listener = super::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let server = super::Arc::new(super::PreviewServer::new(640, 480));
        let task = tokio::spawn(server.serve(listener));
        tokio::time::timeout(super::Duration::from_secs(3), async {
            let mut pending = Vec::new();
            for _ in 0..16 {
                pending.push(tokio_tungstenite::connect_async(&url).await.unwrap().0);
            }
            assert!(tokio_tungstenite::connect_async(&url).await.is_err());
            let mut leaving = pending.pop().unwrap();
            leaving.send(super::Message::text("{")).await.unwrap();
            assert!(!matches!(leaving.next().await, Some(Ok(_))));
            let _replacement = tokio_tungstenite::connect_async(&url).await.unwrap();
        })
        .await
        .unwrap();
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn capture_guard_bounds_upgrade_and_start() {
        for upgrade in [false, true] {
            let (client, stream) = tokio::io::duplex(4096);
            let server = super::Arc::new(super::PreviewServer::new(640, 480));
            let task = tokio::spawn(server.handle_conn(stream));
            let _socket = if upgrade {
                Some(
                    tokio_tungstenite::client_async("ws://localhost/", client)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };
            assert_eq!(
                tokio::time::timeout(super::Duration::from_secs(6), task)
                    .await
                    .unwrap()
                    .unwrap(),
                Err(())
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn capture_guard_rejects_oversized_preview_messages() {
        use futures_util::SinkExt;
        let (client, stream) = tokio::io::duplex(512 * 1024);
        let server = super::Arc::new(super::PreviewServer::new(640, 480));
        let task = tokio::spawn(server.handle_conn(stream));
        let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/", client)
            .await
            .unwrap();
        let message = serde_json::json!({"action":"hello","padding":"x".repeat(256 * 1024)});
        ws.send(super::Message::text(message.to_string()))
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(super::Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            Err(())
        );
    }

    #[test]
    fn enabled_with_port_binds_that_port() {
        assert_eq!(preview_bind_port(true, Some(9997)), Some(9997));
        assert_eq!(preview_bind_port(true, Some(1)), Some(1));
    }

    #[test]
    fn disabled_or_no_port_skips_the_bind() {
        assert_eq!(preview_bind_port(false, Some(9997)), None);
        assert_eq!(preview_bind_port(true, None), None);
        assert_eq!(preview_bind_port(true, Some(0)), None);
        assert_eq!(preview_bind_port(false, None), None);
    }

    #[test]
    fn start_parses_optional_input_id() {
        match parse_start(r#"{"action":"start","tier":"mse","input_id":"/dev/video1"}"#) {
            StartFrame::Start(tier, id, capture) => {
                assert_eq!(capture, super::PreviewCapture::default());
                assert_eq!(tier, PreviewTier::Mse);
                assert_eq!(id.as_deref(), Some("/dev/video1"));
            }
            _ => panic!("expected a start frame"),
        }
        // Absent input_id and an empty string both resolve to None (reuse stored).
        for text in [
            r#"{"action":"start","tier":"webcodecs"}"#,
            r#"{"action":"start","input_id":""}"#,
        ] {
            match parse_start(text) {
                StartFrame::Start(_, id, capture) => {
                    assert_eq!(id, None);
                    assert_eq!(capture, super::PreviewCapture::default());
                }
                _ => panic!("expected a start frame"),
            }
        }
    }

    #[test]
    fn orientation_start_keeps_both_axes_and_family() {
        let StartFrame::Start(_, id, capture) = parse_start(
            r#"{"action":"start","input_id":"front","source_orientation":"portrait","input_mode":"mjpeg","resolution":"3840x2160","framerate":60}"#,
        ) else {
            panic!("invalid start")
        };
        assert_eq!(id.as_deref(), Some("front"));
        assert_eq!(
            capture,
            super::PreviewCapture {
                source_orientation: Some("portrait".into()),
                input_mode: Some("mjpeg".into()),
                resolution: Some("3840x2160".into()),
                framerate: Some(60.0)
            }
        );
    }

    #[test]
    fn start_grammar_distinguishes_not_start_from_malformed() {
        assert!(matches!(
            parse_start(r#"{"action":"hello"}"#),
            StartFrame::NotStart
        ));
        assert!(matches!(parse_start("not json"), StartFrame::Malformed));
    }
}
