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

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;

use super::framing::{encode_au_frame, AccessUnit, CodecConfig};
use super::levels::AudioLevel;
use super::session::{LegState, PreviewTier, SessionRegistry};

/// Default fan-out buffer. A consumer that falls this far behind is lagged and
/// silently skipped — preview tolerates dropped frames (leaky semantics).
const BROADCAST_CAPACITY: usize = 256;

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
    /// An encoded access unit / media segment.
    Au(AccessUnit),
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

/// Activation hook for the shared encode leg. Implemented by the gst leg
/// ([`super::leg`]); a no-op in headless tests.
pub trait LegControl: Send + Sync {
    /// Bring the preview encoder to PLAYING (`true`) or back to idle (`false`).
    fn set_active(&self, active: bool);
}

/// A [`LegControl`] that does nothing — for hosts/tests without a live pipeline.
pub struct NoopLeg;

impl LegControl for NoopLeg {
    fn set_active(&self, _active: bool) {}
}

/// The preview WebSocket server. Construct, hand out [`PreviewServer::publisher`]
/// to the encode leg, then [`PreviewServer::serve`] a bound listener.
pub struct PreviewServer {
    tx: broadcast::Sender<PreviewEvent>,
    coded_width: u32,
    coded_height: u32,
    leg: Arc<dyn LegControl>,
    registry: Arc<Mutex<SessionRegistry>>,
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
        }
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

        let tier = read_start_tier(&mut read).await.ok_or(())?;

        let (session_id, activate) = {
            let mut reg = self.registry.lock().await;
            let id = reg.start(tier);
            let activate = reg.active_count() == 1;
            (id, activate)
        };
        // Activation may build and start a standalone idle-preview pipeline (Todo
        // 58) — a blocking gst operation — so run it OFF the tokio worker and
        // outside the registry lock, keeping every other preview connection
        // answerable while it builds.
        if activate {
            let leg = Arc::clone(&self.leg);
            let _ = tokio::task::spawn_blocking(move || leg.set_active(true)).await;
        }

        let mut rx = self.tx.subscribe();
        let mut sent_config = false;
        let mut seen_keyframe = false;
        let mut level_seq = 0u64;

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
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        Some(Ok(_)) => {}
                    }
                }
            }
        }

        let deactivate = {
            let mut reg = self.registry.lock().await;
            reg.stop(&session_id);
            reg.leg_state() == LegState::Idle
        };
        if deactivate {
            let leg = Arc::clone(&self.leg);
            let _ = tokio::task::spawn_blocking(move || leg.set_active(false)).await;
        }
        Ok(())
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
            PreviewEvent::Au(au) => self.render_au(au, tier, sent_config, seen_keyframe),
        }
    }

    fn render_au(
        &self,
        au: &AccessUnit,
        tier: PreviewTier,
        sent_config: &mut bool,
        seen_keyframe: &mut bool,
    ) -> Vec<Message> {
        let mut out = Vec::new();
        if !*sent_config {
            match tier {
                // Derive the WebCodecs description from the first keyframe's SPS/PPS.
                PreviewTier::WebCodecs if au.keyframe => {
                    if let Some(cfg) = CodecConfig::webcodecs_from_keyframe(
                        &au.data,
                        self.coded_width,
                        self.coded_height,
                    ) {
                        out.push(Message::text(cfg.to_json()));
                        *sent_config = true;
                    } else {
                        return out;
                    }
                }
                // MSE must wait for the init segment (a Config event); WebCodecs
                // must wait for a keyframe to configure from.
                _ => return out,
            }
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

/// Read the opening `{ "action":"start", "tier":"webcodecs"|"mse" }` request.
/// A missing/invalid tier defaults to WebCodecs.
async fn read_start_tier<S>(read: &mut S) -> Option<PreviewTier>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(Ok(msg)) = read.next().await {
        match msg {
            Message::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).ok()?;
                if value.get("action").and_then(|a| a.as_str()) != Some("start") {
                    continue;
                }
                let tier = value
                    .get("tier")
                    .and_then(|t| t.as_str())
                    .and_then(PreviewTier::parse)
                    .unwrap_or(PreviewTier::WebCodecs);
                return Some(tier);
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::preview_bind_port;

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
}
