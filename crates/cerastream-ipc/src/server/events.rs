//! Turning a subscription's ring items into lines for the connection's writer.

use std::sync::Arc;

use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;
use tracing::warn;

use super::outbox::Outbox;
use super::subscription::Subscription;
use super::IpcServer;
use crate::events::EventEnvelope;
use crate::messages::EventTopic;

/// One item from a subscription's event ring.
pub(super) enum Received {
    Event(Arc<EventEnvelope>),
    Lagged(u64),
}

impl IpcServer {
    /// Feed what the event arm received into the writer. `Err` closes the connection.
    pub(super) fn on_event(
        &self,
        event: Option<Result<Arc<EventEnvelope>, broadcast::error::RecvError>>,
        outbox: &mut Outbox,
        subscription: &mut Subscription,
    ) -> Result<(), ()> {
        let received = match event {
            Some(Ok(envelope)) => Received::Event(envelope),
            Some(Err(broadcast::error::RecvError::Lagged(skipped))) => Received::Lagged(skipped),
            Some(Err(broadcast::error::RecvError::Closed)) => {
                subscription.receiver = None;
                return Ok(());
            }
            None => unreachable!("next_event only yields while subscribed"),
        };
        self.offer(received, outbox, subscription)
    }

    /// Start the next line once the writer is idle: a queued reply first, then a
    /// held level, then, unless a Stop is owed its reply, the next accepted event
    /// already in the ring.
    pub(super) fn pump(
        &self,
        outbox: &mut Outbox,
        subscription: &mut Subscription,
    ) -> Result<(), ()> {
        if outbox.is_writing() || outbox.start_reply() {
            return Ok(());
        }
        // A held level starts only if no later fence withholds it, as one would an
        // event still in the ring (a resubscribe has already dropped it).
        if let Some(held) = outbox.take_held() {
            if !self.bus.is_fenced(&held) {
                outbox.start(subscription.event_line(&held)?);
                return Ok(());
            }
        }
        while outbox.may_start_optional() {
            let Some(receiver) = subscription.receiver.as_mut() else {
                break;
            };
            let received = match receiver.try_recv() {
                Ok(envelope) => Received::Event(envelope),
                Err(TryRecvError::Lagged(skipped)) => Received::Lagged(skipped),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => {
                    subscription.receiver = None;
                    break;
                }
            };
            self.offer(received, outbox, subscription)?;
        }
        Ok(())
    }

    /// Start the line one ring item produces, if any. A counted must-deliver frame
    /// lost upstream closes the connection once it has sent what it owes, so the
    /// client reconnects and reconciles. `Err` (an encoding failure) closes it now.
    fn offer(
        &self,
        received: Received,
        outbox: &mut Outbox,
        subscription: &mut Subscription,
    ) -> Result<(), ()> {
        match received {
            Received::Event(envelope) => {
                if subscription.took(&envelope).is_err() {
                    warn!("subscriber lost a must-deliver event upstream; closing connection");
                    outbox.close();
                    return Ok(());
                }
                // Read before the fence check: a fence set between the two withholds a
                // level published before it rather than holding it past the reply.
                let level_fences = (envelope.params.topic() == EventTopic::AudioLevel)
                    .then(|| self.bus.fences(EventTopic::AudioLevel));
                if subscription.accepts(&envelope) && !self.bus.is_fenced(&envelope) {
                    if let Some(envelope) = outbox.defer(envelope, level_fences) {
                        outbox.start(subscription.event_line(&envelope)?);
                    }
                }
            }
            Received::Lagged(skipped) => {
                if subscription.lagged(&self.bus).is_err() {
                    warn!(
                        skipped,
                        "subscriber lagged past must-deliver events; closing connection"
                    );
                    outbox.close();
                    return Ok(());
                }
                warn!(
                    skipped,
                    "subscriber lagged; some events dropped (will resync)"
                );
                if let Some(line) = subscription.resync(self)? {
                    outbox.start(line);
                }
            }
        }
        Ok(())
    }
}
