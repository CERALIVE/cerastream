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
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex as SyncMutex;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;

use super::framing::{encode_au_frame, AccessUnit, CodecConfig};
use super::levels::AudioLevel;
use super::session::{LegState, PreviewTier, SessionRegistry};

/// Default fan-out buffer. A consumer that falls this far behind is lagged and
/// silently skipped — preview tolerates dropped frames (leaky semantics).
const BROADCAST_CAPACITY: usize = 256;

/// Server-issued liveness ping cadence. A healthy preview viewer is application
/// *silent* after `start` — it just renders the video it receives — so a dead or
/// stale peer (a killed browser, a frozen tab) is detected by a missed pong
/// deadline, NEVER by inbound inactivity (Todo 10 item 5).
const PREVIEW_PING_INTERVAL: Duration = Duration::from_secs(5);

/// A peer that answers no ping within this deadline is evicted and counts as a
/// disconnect. ~10 s so a killed browser frees its consumer slot promptly and the
/// idle pipeline can tear down (eviction + debounce ≈ 12 s to pipeline-NULL).
const PREVIEW_PONG_DEADLINE: Duration = Duration::from_secs(10);

/// The last consumer leaving tears the idle pipeline to NULL after only this short
/// debounce — long enough solely to coalesce an *instant re-dial*. The 30 s
/// "stopped watching" grace lives in the CLIENT (Todo 11); the engine keeps NO
/// stacked server-side grace (Todo 10 item 5: single-owner teardown).
const IDLE_TEARDOWN_DEBOUNCE: Duration = Duration::from_secs(2);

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

/// A typed reason the on-demand idle preview could not produce frames for a
/// connecting client. Emitted as a `{"type":"preview-error","reason":...}` text
/// frame on the same control channel as `codec-config`; CeraUI (Todo 11) switches
/// on `reason` to render a distinct, honest state instead of an endless
/// "Connecting…".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewSourceFailure {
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
}

impl PreviewSourceFailure {
    /// The stable wire string CeraUI switches on.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PreviewSourceFailure::NoSourceApplied => "no-source-applied",
            PreviewSourceFailure::SourceUnavailable => "source-unavailable",
            PreviewSourceFailure::DeviceBusy => "device-busy",
            PreviewSourceFailure::PipelineFailed => "pipeline-failed",
            PreviewSourceFailure::PassthroughActive => "passthrough-active",
        }
    }

    /// The `type:"preview-error"` control-channel text frame for this failure.
    #[must_use]
    pub fn to_json(self) -> String {
        serde_json::json!({ "type": "preview-error", "reason": self.as_str() }).to_string()
    }
}

/// The outcome of activating the shared preview leg for a connecting consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewActivation {
    /// Frames are (or will shortly be) produced — nothing to tell the client.
    Active,
    /// A typed failure the server emits to the client as a `preview-error` frame.
    Failed(PreviewSourceFailure),
}

/// Activation hook for the shared encode leg. Implemented by the gst director
/// ([`super::leg`] / the engine's preview director); a no-op in headless tests.
pub trait LegControl: Send + Sync {
    /// A consumer connected: bring the shared preview up, previewing the applied
    /// capture device `input_id` (the client's resolved device id, or `None` when
    /// none was applied / a reconnect omitted it). Returns a typed outcome so the
    /// server can surface a failure to the client.
    fn activate(&self, input_id: Option<&str>) -> PreviewActivation;
    /// The last consumer left: return the shared preview to idle.
    fn deactivate(&self);
}

/// A [`LegControl`] that does nothing — for hosts/tests without a live pipeline.
pub struct NoopLeg;

impl LegControl for NoopLeg {
    fn activate(&self, _input_id: Option<&str>) -> PreviewActivation {
        PreviewActivation::Active
    }
    fn deactivate(&self) {}
}

/// Per-connection preview timing knobs (server ping cadence, pong deadline, idle
/// teardown debounce). Production uses [`PreviewTimings::default`]; tests inject
/// short values to exercise eviction and teardown deterministically.
#[derive(Debug, Clone, Copy)]
pub struct PreviewTimings {
    pub ping_interval: Duration,
    pub pong_deadline: Duration,
    pub teardown_debounce: Duration,
}

impl Default for PreviewTimings {
    fn default() -> Self {
        Self {
            ping_interval: PREVIEW_PING_INTERVAL,
            pong_deadline: PREVIEW_PONG_DEADLINE,
            teardown_debounce: IDLE_TEARDOWN_DEBOUNCE,
        }
    }
}

/// Token-superseded debounce for the last-consumer idle teardown. Each last-leave
/// issues a token that fires after the debounce; a re-connect cancels it, and a
/// later leave issues a *newer* token that supersedes any older one. Pure and
/// timer-free so the cancel/expiry decision is unit-testable (Todo 10 item 5).
#[derive(Debug, Default)]
struct TeardownDebounce {
    pending: Option<u64>,
    next: u64,
}

impl TeardownDebounce {
    /// The last consumer left: issue a teardown token to fire after the debounce.
    fn schedule(&mut self) -> u64 {
        let token = self.next;
        self.next += 1;
        self.pending = Some(token);
        token
    }

    /// A consumer (re)connected: cancel any pending teardown (an instant re-dial
    /// keeps the still-warm idle pipeline).
    fn cancel(&mut self) {
        self.pending = None;
    }

    /// The scheduled task woke with `token`: is it still the current teardown (not
    /// cancelled by a re-dial nor superseded by a later leave)?
    fn should_fire(&self, token: u64) -> bool {
        self.pending == Some(token)
    }

    /// Consume the fire so a duplicate wake cannot tear down twice.
    fn fired(&mut self, token: u64) {
        if self.pending == Some(token) {
            self.pending = None;
        }
    }
}

/// Server-side state shared across a preview server's connections: the last applied
/// device id (reused when a reconnect omits `input_id`) and the idle-teardown
/// debounce. Guarded by a fast sync mutex, never held across an `.await`.
#[derive(Default)]
struct PreviewShared {
    last_input_id: Option<String>,
    teardown: TeardownDebounce,
    /// The shared leg is activated across a whole consumer span, extended by the
    /// teardown debounce — so a re-dial within the window reuses the warm pipeline
    /// instead of re-activating. Cleared only when the debounced teardown fires.
    leg_active: bool,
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
        }
    }

    /// Override the ping/pong/teardown timings — production keeps the defaults;
    /// tests inject short values to exercise eviction and teardown deterministically.
    #[must_use]
    pub fn with_timings(mut self, timings: PreviewTimings) -> Self {
        self.timings = timings;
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
        // Activation may build and start a standalone idle-preview pipeline (Todo
        // 58) — a blocking gst operation — so run it OFF the tokio worker and
        // outside the registry lock, keeping every other preview connection
        // answerable while it builds. A typed failure surfaces to this client.
        if activate {
            let leg = Arc::clone(&self.leg);
            let applied = applied.clone();
            if let Ok(PreviewActivation::Failed(reason)) =
                tokio::task::spawn_blocking(move || leg.activate(applied.as_deref())).await
            {
                let _ = write.send(Message::text(reason.to_json())).await;
            }
        }

        let mut rx = self.tx.subscribe();
        let mut sent_config = false;
        let mut seen_keyframe = false;
        let mut level_seq = 0u64;

        // Server-issued liveness ping: a healthy viewer is application-silent after
        // `start`, so a dead/stale peer is caught by a missed pong deadline (never
        // by inbound inactivity). The first tick fires immediately (a harmless early
        // ping); the deadline is re-armed on every pong.
        let mut ping = tokio::time::interval(self.timings.ping_interval);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_pong = Instant::now();
        let mut ping_seq = 0u64;

        loop {
            tokio::select! {
                event = rx.recv() => {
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

        let now_idle = {
            let mut reg = self.registry.lock().await;
            reg.stop(&session_id);
            reg.leg_state() == LegState::Idle
        };
        if now_idle {
            Arc::clone(&self).schedule_idle_teardown();
        }
        Ok(())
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
    use super::{
        parse_start, preview_bind_port, PreviewSourceFailure, PreviewTier, StartFrame,
        TeardownDebounce,
    };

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
        ];
        for (failure, wire) in cases {
            assert_eq!(failure.as_str(), wire);
            let json: serde_json::Value =
                serde_json::from_str(&failure.to_json()).expect("failure frame is valid json");
            assert_eq!(json["type"], "preview-error");
            assert_eq!(json["reason"], wire);
        }
    }

    #[test]
    fn teardown_debounce_fires_only_the_current_uncancelled_token() {
        let mut d = TeardownDebounce::default();

        // A scheduled teardown fires when its token wakes uncancelled.
        let t0 = d.schedule();
        assert!(d.should_fire(t0), "a fresh teardown fires on wake");

        // A re-dial cancels it: the scheduled wake is now a no-op.
        d.cancel();
        assert!(
            !d.should_fire(t0),
            "an instant re-dial cancels the teardown"
        );

        // A later leave supersedes an older still-pending token.
        let t1 = d.schedule();
        let t2 = d.schedule();
        assert!(!d.should_fire(t1), "an older token is superseded");
        assert!(d.should_fire(t2), "only the newest token fires");

        // Firing consumes it, so a duplicate wake cannot tear down twice.
        d.fired(t2);
        assert!(!d.should_fire(t2), "a fired teardown does not fire again");
    }
}
