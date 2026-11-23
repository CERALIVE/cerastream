//! The preview WebSocket server (ADR-0002 §5, Task 27). cerastream serves the
//! WebCodecs/MSE preview channel directly: a client connects, sends a `start`
//! request naming its tier, then receives a single `codec-config` message
//! followed by a **keyframe-first** access-unit stream (binary) interleaved with
//! `audio-level` JSON events.
//!
//! Many clients share one [`broadcast`] of [`PreviewEvent`]s — one encode leg,
//! N consumers. The first consumer activates the leg via [`LegControl`]; the last
//! to leave returns it to idle (zero idle cost).

use std::sync::Arc;
use std::time::Instant;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex as SyncMutex;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;

use super::config_cache::ConfigCache;
use super::framing::{encode_au_frame, AccessUnit, CodecConfig};
use super::leg_control::{LegControl, NoopLeg, PreviewActivation, PreviewSourceFailure};
use super::levels::AudioLevel;
use super::session::{LegState, PreviewTier, SessionRegistry};
use super::teardown::{PreviewShared, PreviewTimings};
use super::webrtc::{RemoteSessionManager, StunConfig};
#[cfg(feature = "webrtc")]
use futures_util::stream::{SplitSink, SplitStream};
#[cfg(feature = "webrtc")]
use tokio_tungstenite::WebSocketStream;

/// The split halves of one accepted preview WebSocket, threaded into the WebRTC
/// signaling driver ([`super::webrtc::ws`], feature `webrtc`).
#[cfg(feature = "webrtc")]
pub(crate) type WsWrite = SplitSink<WebSocketStream<TcpStream>, Message>;
#[cfg(feature = "webrtc")]
pub(crate) type WsRead = SplitStream<WebSocketStream<TcpStream>>;

/// Default fan-out buffer. A consumer that falls this far behind is lagged and
/// silently skipped — preview tolerates dropped frames (leaky semantics).
const BROADCAST_CAPACITY: usize = 256;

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

/// After the typed failure, only control remains: answer pings and honour the
/// documented explicit `webrtc-stop` (a plain WS close does the same), so a
/// stopped failed viewer never lingers on a dead session.
#[cfg(feature = "webrtc")]
async fn await_failure_control(write: &mut WsWrite, read: &mut WsRead) {
    while let Some(message) = read.next().await {
        match message {
            Ok(Message::Ping(payload)) => {
                if write.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
            }
            Ok(Message::Text(text)) if is_webrtc_stop(&text) => break,
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

#[cfg(feature = "webrtc")]
fn is_webrtc_stop(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .is_some_and(|value| {
            value.get("action").and_then(|action| action.as_str()) == Some("webrtc-stop")
        })
}

/// The preview WebSocket server. Construct, hand out [`PreviewServer::publisher`]
/// to the encode leg, then [`PreviewServer::serve`] a bound listener.
pub struct PreviewServer {
    tx: broadcast::Sender<PreviewEvent>,
    coded_width: u32,
    coded_height: u32,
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
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            tx,
            coded_width,
            coded_height,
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

    /// Accept connections until the listener errors fatally. Each connection runs
    /// independently on the shared event bus.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        while let Ok((stream, _peer)) = listener.accept().await {
            let server = Arc::clone(&self);
            tokio::spawn(async move {
                let _ = server.handle_conn(stream).await;
            });
        }
    }

    async fn handle_conn(self: Arc<Self>, stream: TcpStream) -> Result<(), ()> {
        let ws = tokio_tungstenite::accept_async(stream)
            .await
            .map_err(|_| ())?;
        let (mut write, mut read) = ws.split();

        let (tier, input_id) = read_start(&mut read).await.ok_or(())?;

        // A build without the `webrtc` feature cannot serve the WebRTC tier. SAY
        // SO before closing: a bare close is indistinguishable from a dropped
        // connection, so a client that gets only silence retries the same dead
        // rung ("Reconnecting… (attempt N)") instead of descending to MSE.
        #[cfg(not(feature = "webrtc"))]
        if tier == PreviewTier::Webrtc {
            let frame =
                super::webrtc::failed_frame(None, super::webrtc::PreviewFailureReason::Unsupported);
            let _ = write.send(Message::text(frame)).await;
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
        let mut rx = self.tx.subscribe();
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
        let mut seen_keyframe = false;
        let mut level_seq = 0u64;

        let (mut sent_config, mut reported) = self
            .open_consumer(&mut write, tier, applied, activate)
            .await;

        // WebRTC runs its own offer/answer + trickle-ICE signaling loop over this
        // same WS (ADR-0006 §2) instead of the media render loop; it shares the leg
        // activated above so its `webrtcbin` taps the one encode leg (no 2nd encode).
        #[cfg(feature = "webrtc")]
        if tier == PreviewTier::Webrtc {
            self.serve_webrtc(&mut write, &mut read, &mut rx, &session_id, reported)
                .await;
            return Ok(());
        }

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
                event = rx.recv(), if tier != PreviewTier::Webrtc => {
                    match event {
                        Ok(ev) => {
                            let outgoing = self.render(
                                &ev, tier, &mut sent_config, &mut seen_keyframe, &mut level_seq,
                            );
                            for msg in outgoing {
                                if write.send(msg).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                incoming = read.next() => {
                    match incoming {
                        Some(Ok(Message::Ping(p))) => {
                            let _ = write.send(Message::Pong(p)).await;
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
                _ = &mut init_deadline, if !sent_config && !reported => {
                    reported = true;
                    let frame = PreviewSourceFailure::PipelineFailed.to_json();
                    let _ = write.send(Message::text(frame)).await;
                }
                _ = ping.tick() => {
                    if last_pong.elapsed() > self.timings.pong_deadline {
                        break;
                    }
                    ping_seq += 1;
                    if write
                        .send(Message::Ping(ping_seq.to_be_bytes().to_vec().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }

        self.finish_session(&session_id).await;
        Ok(())
    }

    /// Bring the leg up for a connecting consumer and open its tier: replay the
    /// decoder init when one already exists, or report a typed activation failure.
    /// Returns `(sent_config, reported)` — whether the tier is open, and whether a
    /// `preview-error` has already gone out (so the init deadline stays quiet).
    ///
    /// Activation may build and start a standalone idle-preview pipeline (Todo 58)
    /// — a blocking gst operation — so it runs OFF the tokio worker and outside the
    /// registry lock, keeping every other preview connection answerable.
    ///
    /// The caller MUST have subscribed to the bus before calling this: a leg
    /// publishes its `Config` as soon as it starts producing, and `broadcast` drops
    /// anything sent before the receiver exists.
    async fn open_consumer<S>(
        self: &Arc<Self>,
        write: &mut S,
        tier: PreviewTier,
        applied: Option<String>,
        activate: bool,
    ) -> (bool, bool)
    where
        S: SinkExt<Message> + Unpin,
    {
        if !activate {
            // A warm join may have missed the broadcast edge between sessions.
            // Ask the leg before replaying decoder state from the old publisher.
            let leg = Arc::clone(&self.leg);
            let failure = tokio::task::spawn_blocking(move || leg.session_failure())
                .await
                .ok()
                .flatten();
            if let Some(reason) = failure {
                self.config_cache.lock().clear();
                let _ = write.send(Message::text(reason.to_json())).await;
                return (false, true);
            }
            // Warm rejoin: the running leg already published its config and will
            // not publish another, so replay it or this consumer is served nothing.
            let Some(cfg) = self.config_cache.lock().take_for(tier) else {
                return (false, false);
            };
            let _ = write.send(Message::text(cfg.to_json())).await;
            return (true, false);
        }
        self.config_cache.lock().clear();
        let leg = Arc::clone(&self.leg);
        match tokio::task::spawn_blocking(move || leg.activate(applied.as_deref())).await {
            Ok(PreviewActivation::Failed(reason)) => {
                // Un-latch: a same-source re-dial (the ladder's descend, inside the
                // teardown debounce) would otherwise skip activation and be served
                // SILENCE instead of this reason — the endless "Connecting…".
                self.shared.lock().leg_active = false;
                let _ = write.send(Message::text(reason.to_json())).await;
                (false, true)
            }
            // An already-running publisher never republishes its init, so the
            // activation carries it ([`PreviewActivation::Resumed`]). Cache it too,
            // so consumers joining this same span are opened as well.
            Ok(PreviewActivation::Resumed(Some(cfg))) => {
                self.config_cache.lock().record(&cfg);
                if !cfg.matches_tier(tier) {
                    return (false, false);
                }
                let _ = write.send(Message::text(cfg.to_json())).await;
                (true, false)
            }
            _ => (false, false),
        }
    }

    /// Drive one WebRTC preview connection. A typed failure keeps only control
    /// alive: the media consumer has detached, the registry slot (preview demand)
    /// is released at once, and the documented explicit stop or a close ends it.
    #[cfg(feature = "webrtc")]
    async fn serve_webrtc(
        self: &Arc<Self>,
        write: &mut WsWrite,
        read: &mut WsRead,
        rx: &mut broadcast::Receiver<PreviewEvent>,
        session_id: &super::session::SessionId,
        reported: bool,
    ) {
        if reported {
            self.finish_session(session_id).await;
            await_failure_control(write, read).await;
            return;
        }
        let failure = super::webrtc::ws::run_session(
            write,
            read,
            Arc::clone(&self.remote_preview),
            self.stun.clone(),
            rx,
        )
        .await;
        let Some(reason) = failure else {
            self.finish_session(session_id).await;
            return;
        };
        // Never close on the failure itself: a bare close masks the typed reason
        // as a generic reconnect on the client.
        if write.send(Message::text(reason.to_json())).await.is_err() {
            self.finish_session(session_id).await;
            return;
        }
        self.finish_session(session_id).await;
        await_failure_control(write, read).await;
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
        sent_config: &mut bool,
        seen_keyframe: &mut bool,
        level_seq: &mut u64,
    ) -> Vec<Message> {
        if let PreviewEvent::Config(cfg) = event {
            self.config_cache.lock().record(cfg);
        }
        match event {
            PreviewEvent::Config(cfg) if !*sent_config && cfg.matches_tier(tier) => {
                *sent_config = true;
                vec![Message::text(cfg.to_json())]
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
            PreviewEvent::MseSegment(seg) if tier == PreviewTier::Mse && *sent_config => {
                vec![Message::binary(seg.clone())]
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
        sent_config: &mut bool,
        seen_keyframe: &mut bool,
    ) -> Vec<Message> {
        let mut out = Vec::new();
        if !*sent_config {
            if !au.keyframe {
                return out;
            }
            let Some(cfg) =
                CodecConfig::webcodecs_from_keyframe(&au.data, self.coded_width, self.coded_height)
            else {
                return out;
            };
            out.push(Message::text(cfg.to_json()));
            *sent_config = true;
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

/// Read the opening `{ "action":"start", "tier":"webcodecs"|"mse", "input_id":? }`
/// request. A missing/invalid tier defaults to WebCodecs. The optional `input_id`
/// carries CeraUI's resolved capture-device id (matching `list-devices`); it is
/// additive — an old client that omits it just relies on the server's stored value.
async fn read_start<S>(read: &mut S) -> Option<(PreviewTier, Option<String>)>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(Ok(msg)) = read.next().await {
        match msg {
            Message::Text(text) => match parse_start(&text) {
                StartFrame::Start(tier, input_id) => return Some((tier, input_id)),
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
    Start(PreviewTier, Option<String>),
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
    StartFrame::Start(tier, input_id)
}

#[cfg(test)]
mod tests {
    use super::{parse_start, preview_bind_port, PreviewTier, StartFrame};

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
            StartFrame::Start(tier, id) => {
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
                StartFrame::Start(_, id) => assert_eq!(id, None),
                _ => panic!("expected a start frame"),
            }
        }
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
