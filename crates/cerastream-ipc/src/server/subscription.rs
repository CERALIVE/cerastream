//! A connection's event subscription: which frames it takes, how it numbers them,
//! and whether a lag may have cost it a frame it must not silently lose.

use std::sync::Arc;

use tokio::sync::broadcast;

use super::outbox::encode_line;
use super::IpcServer;
use crate::bus::{EventAudience, EventBus, Numbering};
use crate::events::EventEnvelope;
use crate::messages::EventTopic;

/// The lag-close scope (r17 D6), decided here and nowhere else. Owner-confirmed
/// 2026-12-06: only authority-mode subscriptions are closed for a possibly lost
/// `error` or `config-change` frame; every other subscription keeps today's resume.
/// Today's CeraUI session client subscribes in ordinary mode with auto-reconnect
/// off and treats a server close as engine loss. Widening this needs a CeraUI and
/// SDK release that reconnects and reconciles on a close from the same engine
/// instance (`hello.instance_id`).
pub(super) fn counts_must_deliver(authority: bool) -> bool {
    authority
}

pub(super) struct Lost;

#[derive(Default)]
pub(super) struct Subscription {
    pub(super) receiver: Option<broadcast::Receiver<Arc<EventEnvelope>>>,
    pub(super) topics: Vec<EventTopic>,
    // The first status subscription fixes the mode (snapshot, authority) even if
    // topics change later, so one socket never mixes sequence spaces.
    pub(super) status_mode: Option<(bool, bool)>,
    pub(super) status_snapshot: bool,
    /// Receives lifecycle status frames only, and a fresh snapshot after a lag.
    pub(super) authority: bool,
    /// After a lag resync, status frames older than the snapshot are skipped.
    pub(super) resync_floor: u64,
    /// Per counted must-deliver topic, once each, the `seq` its next frame must
    /// carry. Such frames reach the ring in numbering order, so a skipped number
    /// was lost.
    pub(super) counted: Vec<(EventTopic, u64)>,
    /// After a lag: how many ring items sent before it are still to take, and the
    /// numbering then. Every counted frame numbered before the lag arrives among
    /// those items unless the lag cost it.
    pub(super) window: Option<(usize, Numbering)>,
}

impl Subscription {
    pub(super) fn accepts(&self, event: &EventEnvelope) -> bool {
        let topic = event.params.topic();
        if !self.topics.contains(&topic) {
            return false;
        }
        if topic != EventTopic::Status {
            return true;
        }
        if self.authority {
            return event.lifecycle && event.authority_seq >= self.resync_floor;
        }
        event.audience != EventAudience::Authority
            && (!self.status_snapshot || event.audience == EventAudience::Everyone)
    }

    pub(super) fn took(&mut self, event: &EventEnvelope) -> Result<(), Lost> {
        let (topic, seq) = (event.params.topic(), event.params.seq());
        if let Some((_, next)) = self
            .counted
            .iter_mut()
            .find(|(counted, _)| *counted == topic)
        {
            if seq != *next {
                return Err(Lost);
            }
            *next = seq + 1;
        }
        let Some((left, due)) = self.window.as_mut() else {
            return Ok(());
        };
        *left -= 1;
        if *left > 0 {
            return Ok(());
        }
        let due = *due;
        self.window = None;
        self.settled(&due)
    }

    fn settled(&self, due: &Numbering) -> Result<(), Lost> {
        if self
            .counted
            .iter()
            .all(|&(topic, next)| next >= due.next(topic))
        {
            Ok(())
        } else {
            Err(Lost)
        }
    }

    /// The ring lagged: decide now if nothing counted can be missing, or else watch
    /// the items it still holds for every counted frame numbered before the lag.
    pub(super) fn lagged(&mut self, bus: &EventBus) -> Result<(), Lost> {
        let Some(receiver) = self.receiver.as_ref() else {
            return Ok(());
        };
        if self.counted.is_empty() {
            return Ok(());
        }
        let (left, due) = bus.mark(receiver);
        if self.settled(&due).is_ok() {
            return Ok(());
        }
        if left == 0 {
            return Err(Lost);
        }
        self.window = Some((left, due));
        Ok(())
    }

    /// After a lag, an authority subscriber never misses a lifecycle fact: it
    /// gets the current lifecycle, then only newer frames. Others just resume.
    pub(super) fn resync(&mut self, server: &IpcServer) -> Result<Option<Vec<u8>>, ()> {
        if !self.authority {
            return Ok(None);
        }
        let Some(snapshot) = server.engine.authority_snapshot(&server.bus) else {
            return Ok(None);
        };
        self.resync_floor = snapshot.authority_seq;
        encode_line(&self.numbered(snapshot)).map(Some)
    }

    /// A snapshot in this subscription's numbering: an authority subscriber's
    /// watermark is its own order of lifecycle facts.
    pub(super) fn numbered(&self, mut snapshot: EventEnvelope) -> EventEnvelope {
        if self.authority {
            snapshot.stamp_authority_capture_transition();
            snapshot.params.set_seq(snapshot.authority_seq);
        }
        snapshot
    }

    pub(super) fn event_line(&self, event: &EventEnvelope) -> Result<Vec<u8>, ()> {
        if self.status_snapshot && event.params.topic() == EventTopic::Status {
            let mut opted_in = event.clone();
            let seq = if self.authority {
                opted_in.stamp_authority_capture_transition();
                event.authority_seq
            } else {
                event.params.seq()
            };
            opted_in.params.set_seq(seq.saturating_add(1));
            return encode_line(&opted_in);
        }
        encode_line(event)
    }
}
