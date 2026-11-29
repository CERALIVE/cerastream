//! Event broadcast fan-out (ADR-0002 §2, "Events").
//!
//! [`EventBus`] is a multi-producer, multi-subscriber channel. Every subscribed
//! connection gets a [`broadcast::Receiver`]; publishing fans one event out to all
//! of them. Each event type carries its own monotonic `seq` (mirroring CeraUI's
//! per-type broadcast `seq`), assigned here at publish time so the counter is
//! authoritative and shared across all subscribers — two subscribers always
//! observe the *same* `seq` for the *same* event.
//!
//! A dropped or lagging subscriber never stalls the others: `broadcast` keeps a
//! bounded ring buffer; a slow receiver gets `RecvError::Lagged` (it can resync)
//! while every other receiver keeps flowing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use crate::events::{Event, EventEnvelope, StopSettlement};
use crate::messages::{EventTopic, StreamState};
use crate::start_attempt::StartAttemptId;

/// Default ring-buffer depth for the broadcast channel. Large enough that a
/// briefly-slow subscriber resyncs instead of stalling; small enough to bound
/// memory under a wedged client.
pub const DEFAULT_BUS_CAPACITY: usize = 1024;

#[derive(Debug)]
struct Inner {
    sender: broadcast::Sender<Arc<EventEnvelope>>,
    seqs: [AtomicU64; EventTopic::ALL.len()],
    /// Per topic, the first `seq` a subscriber may still be given; see [`EventBus::fence`].
    floors: [AtomicU64; EventTopic::ALL.len()],
    lifecycle: Mutex<Option<Lifecycle>>,
}

#[derive(Debug)]
struct Lifecycle {
    state: StreamState,
    attempt: Option<StartAttemptId>,
    stop_settlement: Option<StopSettlement>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EventAudience {
    #[default]
    Everyone,
    LegacyStatus,
}

/// A cloneable handle to the event broadcast channel. The engine publishes; each
/// subscribed connection holds a [`broadcast::Receiver`] obtained via [`Self::subscribe`].
#[derive(Clone, Debug)]
pub struct EventBus {
    inner: Arc<Inner>,
}

impl EventBus {
    /// Create a bus with the [`DEFAULT_BUS_CAPACITY`] ring buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_BUS_CAPACITY)
    }

    /// Create a bus with an explicit ring-buffer capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let (sender, _rx) = broadcast::channel(capacity);
        Self {
            inner: Arc::new(Inner {
                sender,
                seqs: std::array::from_fn(|_| AtomicU64::new(0)),
                floors: std::array::from_fn(|_| AtomicU64::new(0)),
                lifecycle: Mutex::new(None),
            }),
        }
    }

    /// Subscribe to the event stream. The receiver only sees events published
    /// *after* it subscribes (per-connection subscriptions, ADR-0002 §6).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<EventEnvelope>> {
        self.inner.sender.subscribe()
    }

    /// Seed the lifecycle projection before the engine starts serving IPC.
    pub fn initialize_lifecycle(&self) {
        *self.lifecycle() = Some(Lifecycle {
            state: StreamState::Idle,
            attempt: None,
            stop_settlement: None,
        });
    }

    /// Publish a lifecycle edge. The engine calls this under its state lock.
    pub fn publish_lifecycle(&self, event: Event) -> u64 {
        let mut lifecycle = self.lifecycle();
        if let Event::Status {
            state,
            attempt_id,
            stop_settlement,
            ..
        } = &event
        {
            *lifecycle = Some(Lifecycle {
                state: *state,
                attempt: attempt_id.clone(),
                stop_settlement: stop_settlement.clone(),
            });
        }
        self.send(event, EventAudience::Everyone)
    }

    pub(crate) fn subscribe_with_status(
        &self,
    ) -> (
        broadcast::Receiver<Arc<EventEnvelope>>,
        Option<EventEnvelope>,
    ) {
        let lifecycle = self.lifecycle();
        let receiver = self.subscribe();
        let snapshot = lifecycle.as_ref().map(|current| {
            let mut snapshot =
                Event::status(current.state, current.state == StreamState::Streaming, None)
                    .with_attempt(current.attempt.clone())
                    .with_stop_settlement(current.stop_settlement.clone())
                    .as_snapshot();
            let seq = &self.inner.seqs[topic_index(EventTopic::Status)];
            // The opted-in view reserves zero without changing legacy numbering.
            snapshot.set_seq(seq.load(Ordering::Relaxed));
            EventEnvelope::new(snapshot)
        });
        (receiver, snapshot)
    }

    fn lifecycle(&self) -> std::sync::MutexGuard<'_, Option<Lifecycle>> {
        self.inner
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Withhold every event already published on `topic` that the server has not yet
    /// picked for a subscriber. Call it under the lock that orders the topic's
    /// publications, so everything published before the change it marks is withheld.
    pub fn fence(&self, topic: EventTopic) {
        let index = topic_index(topic);
        let next = self.inner.seqs[index].load(Ordering::SeqCst);
        self.inner.floors[index].store(next, Ordering::SeqCst);
    }

    /// Whether `event` was published before its topic's latest [`Self::fence`].
    #[must_use]
    pub fn is_fenced(&self, event: &EventEnvelope) -> bool {
        let floor = &self.inner.floors[topic_index(event.params.topic())];
        event.params.seq() < floor.load(Ordering::SeqCst)
    }

    /// Current number of active subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.inner.sender.receiver_count()
    }

    /// Assign the next per-topic `seq` to `event`, wrap it in its notification
    /// envelope, and fan it out to all subscribers. Returns the assigned `seq`.
    /// Publishing with no subscribers is a no-op success (the engine reports facts
    /// regardless of who is listening).
    pub fn publish(&self, event: Event) -> u64 {
        if let Some(key) = event.lifecycle_key() {
            let lifecycle = self.lifecycle();
            let audience = match lifecycle.as_ref() {
                Some(current) if (current.state, current.attempt.as_ref()) != key => {
                    EventAudience::LegacyStatus
                }
                _ => EventAudience::Everyone,
            };
            return self.send(event, audience);
        }
        self.send(event, EventAudience::Everyone)
    }

    fn send(&self, mut event: Event, audience: EventAudience) -> u64 {
        let idx = topic_index(event.topic());
        let seq = self.inner.seqs[idx].fetch_add(1, Ordering::Relaxed);
        event.set_seq(seq);
        let mut envelope = EventEnvelope::new(event);
        envelope.audience = audience;
        let _ = self.inner.sender.send(Arc::new(envelope));
        seq
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

fn topic_index(topic: EventTopic) -> usize {
    match topic {
        EventTopic::Status => 0,
        EventTopic::Switch => 1,
        EventTopic::Device => 2,
        EventTopic::Bitrate => 3,
        EventTopic::SrtStats => 4,
        EventTopic::Error => 5,
        EventTopic::Preview => 6,
        EventTopic::AudioLevel => 7,
        EventTopic::ConfigChange => 8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::StreamState;

    fn status(streaming: bool) -> Event {
        let state = if streaming {
            StreamState::Streaming
        } else {
            StreamState::Idle
        };
        Event::status(state, streaming, None)
    }

    #[tokio::test]
    async fn two_subscribers_receive_identical_sequences() {
        let bus = EventBus::new();
        let mut a = bus.subscribe();
        let mut b = bus.subscribe();

        bus.publish(status(true));
        bus.publish(status(false));
        bus.publish(status(true));

        let mut a_seqs = Vec::new();
        let mut b_seqs = Vec::new();
        for _ in 0..3 {
            a_seqs.push(a.recv().await.unwrap().params.seq());
            b_seqs.push(b.recv().await.unwrap().params.seq());
        }
        assert_eq!(a_seqs, vec![0, 1, 2]);
        assert_eq!(a_seqs, b_seqs, "both subscribers see the same seq stream");
    }

    #[tokio::test]
    async fn seq_is_monotonic_per_topic() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        // Interleave two topics; each has its OWN counter.
        bus.publish(status(true)); // status seq 0
        bus.publish(Event::Bitrate {
            seq: 0,
            current_bitrate: 4000,
            max_bitrate: 6000,
        }); // bitrate seq 0
        bus.publish(status(false)); // status seq 1

        let e0 = rx.recv().await.unwrap();
        let e1 = rx.recv().await.unwrap();
        let e2 = rx.recv().await.unwrap();
        assert_eq!(e0.params.seq(), 0);
        assert_eq!(e1.params.seq(), 0); // separate counter
        assert_eq!(e2.params.seq(), 1);
    }

    #[tokio::test]
    async fn dropping_one_subscriber_does_not_stall_the_other() {
        let bus = EventBus::new();
        let a = bus.subscribe();
        let mut b = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);

        drop(a); // simulate a client vanishing
        assert_eq!(bus.subscriber_count(), 1);

        bus.publish(status(true));
        let got = b.recv().await.unwrap();
        assert_eq!(got.params.seq(), 0, "survivor keeps receiving");
    }

    #[tokio::test]
    async fn publish_with_no_subscribers_is_a_noop() {
        let bus = EventBus::new();
        let seq = bus.publish(status(true));
        assert_eq!(seq, 0);
        // counter still advanced for the next (possibly-subscribed) event
        assert_eq!(bus.publish(status(false)), 1);
    }
}
