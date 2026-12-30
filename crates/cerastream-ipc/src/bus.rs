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

mod lifecycle;
mod order;

use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use crate::events::{Event, EventEnvelope};
use crate::messages::EventTopic;
use crate::start_attempt::StartAttemptId;
use crate::stream_history::StreamHistoryPublisher;

use lifecycle::Lifecycle;
pub(crate) use order::{must_deliver_in, Numbering, Ring};

/// Default ring-buffer depth for the broadcast channel. Large enough that a
/// briefly-slow subscriber resyncs instead of stalling; small enough to bound
/// memory under a wedged client.
pub const DEFAULT_BUS_CAPACITY: usize = 1024;

/// The engine's proof that a cut's stream is its settled live owner, published
/// with the lifecycle projection it belongs to. Opaque here: this crate cannot
/// name engine graph types. Compared by identity, so republishing the same proof
/// rebuilds nothing.
pub type ProofToken = Arc<dyn Any + Send + Sync>;

/// A settled cut and the engine's proof published with it.
type Cut = (EventEnvelope, Option<ProofToken>);

#[derive(Debug)]
struct Inner {
    /// Today's events, never an authority-only frame: [`EventBus::subscribe`] and
    /// every non-authority socket, so their ring holds exactly what base queued.
    sender: broadcast::Sender<Arc<EventEnvelope>>,
    /// Every event plus authority-only frames, for authority subscriptions alone.
    authority: broadcast::Sender<Arc<EventEnvelope>>,
    seqs: [AtomicU64; EventTopic::ALL.len()],
    /// The authority view's order: one number per lifecycle fact.
    authority_seq: AtomicU64,
    /// Per topic, the first `seq` a subscriber may still be given; see [`EventBus::fence`].
    floors: [AtomicU64; EventTopic::ALL.len()],
    /// Per topic, how many fences have been set.
    fences: [AtomicU64; EventTopic::ALL.len()],
    /// The lifecycle projection, and the publication order: all frames are numbered
    /// and sent under it, and a socket joins its ring and marks a lag under it.
    lifecycle: Mutex<Option<Lifecycle>>,
    history: Mutex<Option<StreamHistoryPublisher>>,
    /// The settled cut a subscriber is given without waiting for the engine, with
    /// the proof published with it; a leaf lock, written only under `lifecycle`,
    /// held only to swap or clone the `Arc`.
    cached: Mutex<Option<Arc<Cut>>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EventAudience {
    #[default]
    Everyone,
    LegacyStatus,
    /// Authority subscribers only: a frame whose only change is an authority fact.
    Authority,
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
        let (authority, _rx) = broadcast::channel(capacity);
        Self {
            inner: Arc::new(Inner {
                sender,
                authority,
                seqs: std::array::from_fn(|_| AtomicU64::new(0)),
                authority_seq: AtomicU64::new(0),
                floors: std::array::from_fn(|_| AtomicU64::new(0)),
                fences: std::array::from_fn(|_| AtomicU64::new(0)),
                lifecycle: Mutex::new(None),
                history: Mutex::new(None),
                cached: Mutex::new(None),
            }),
        }
    }

    /// Subscribe to the event stream. The receiver only sees events published
    /// *after* it subscribes (per-connection subscriptions, ADR-0002 §6).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<EventEnvelope>> {
        self.inner.sender.subscribe()
    }

    pub fn set_stream_history(&self, publisher: StreamHistoryPublisher) {
        *self.history() = Some(publisher);
    }

    pub fn close_stream_history(&self) {
        self.history().take();
    }

    /// Called only by shutdown in the section actually retiring this owner.
    pub fn suppress_shutdown_end(&self, stream: StartAttemptId) {
        if let Some(history) = self.history().as_mut() {
            history.suppress_shutdown_end(stream);
        }
    }

    fn history(&self) -> std::sync::MutexGuard<'_, Option<StreamHistoryPublisher>> {
        self.inner
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        self.inner.floors[topic_index(topic)].store(self.next_seq(topic), Ordering::SeqCst);
        self.inner.fences[topic_index(topic)].fetch_add(1, Ordering::SeqCst);
    }

    /// The `seq` the next event on `topic` will take.
    fn next_seq(&self, topic: EventTopic) -> u64 {
        self.inner.seqs[topic_index(topic)].load(Ordering::SeqCst)
    }

    /// How many fences `topic` has had: a change between two reads means a fence
    /// was set in between, even one that withheld nothing.
    pub(crate) fn fences(&self, topic: EventTopic) -> u64 {
        self.inner.fences[topic_index(topic)].load(Ordering::SeqCst)
    }

    /// Whether `event` was published before its topic's latest [`Self::fence`].
    #[must_use]
    pub fn is_fenced(&self, event: &EventEnvelope) -> bool {
        let floor = &self.inner.floors[topic_index(event.params.topic())];
        event.params.seq() < floor.load(Ordering::SeqCst)
    }

    /// Current number of active subscribers, in-process and socket.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.inner.sender.receiver_count() + self.inner.authority.receiver_count()
    }

    /// Assign the next per-topic `seq` to `event`, wrap it in its notification
    /// envelope, and fan it out to all subscribers. Returns the assigned `seq`.
    /// Publishing with no subscribers is a no-op success (the engine reports facts
    /// regardless of who is listening).
    pub fn publish(&self, event: Event) -> u64 {
        self.publish_locked(&self.lifecycle(), event)
    }

    /// Two ordinary events in one publication order, without a lifecycle edge.
    /// Even publishers outside the engine lock cannot send between them.
    pub fn publish_pair(&self, first: Event, second: Event) {
        let lifecycle = self.lifecycle();
        self.publish_locked(&lifecycle, first);
        self.publish_locked(&lifecycle, second);
    }

    fn publish_locked(&self, lifecycle: &Option<Lifecycle>, event: Event) -> u64 {
        let audience = match (lifecycle, event.lifecycle_key()) {
            (Some(current), Some(key)) if (current.state, current.attempt.as_ref()) != key => {
                EventAudience::LegacyStatus
            }
            _ => EventAudience::Everyone,
        };
        self.send(event, audience, false, false)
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
    use std::cell::RefCell;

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

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Point {
        NumberedNotSent,
        FannedOut,
        Joining,
        Read,
        CutTaken,
        CutReplaced,
    }

    type Hook = Box<dyn FnMut(Point, &EventBus)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn hook(hook: impl FnMut(Point, &EventBus) + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn unhook() {
        HOOK.with(|slot| slot.borrow_mut().take());
    }

    /// Run this thread's hook; a bus call made inside it does not re-enter it.
    pub(super) fn at(point: Point, bus: &EventBus) {
        let taken = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = taken {
            hook(point, bus);
            HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }
}
