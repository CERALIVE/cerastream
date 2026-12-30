//! The publication order: frames are numbered and sent here, lifecycle and
//! must-deliver ones under the lifecycle lock, and a socket joins its ring and
//! marks a lag under that same lock.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use tokio::sync::broadcast;

use super::lifecycle::Lifecycle;
use super::{topic_index, EventAudience, EventBus};
use crate::events::{Event, EventEnvelope};
use crate::messages::EventTopic;

/// The topics whose frames a client must not silently lose (r17 D6).
const MUST_DELIVER: [EventTopic; 2] = [EventTopic::ConfigChange, EventTopic::Error];

/// Which ring a socket subscription reads.
#[derive(Clone, Copy)]
pub(crate) enum Ring {
    Ordinary,
    /// The ordinary ring and an ordinary status snapshot at the same cut.
    OrdinaryWithStatus,
    Authority,
}

/// Where each must-deliver topic's numbering stood: the `seq` its next frame takes.
#[derive(Clone, Copy)]
pub(crate) struct Numbering([u64; MUST_DELIVER.len()]);

impl Numbering {
    /// `topic` is a must-deliver topic.
    pub(crate) fn next(&self, topic: EventTopic) -> u64 {
        let at = MUST_DELIVER.iter().position(|&known| known == topic);
        self.0[at.expect("a must-deliver topic")]
    }
}

/// A socket subscription's join, taken in one step of the publication order.
pub(crate) struct Joined {
    pub(crate) receiver: broadcast::Receiver<Arc<EventEnvelope>>,
    pub(crate) status: Option<EventEnvelope>,
    /// Every must-deliver frame numbered below this was sent before the join;
    /// every later one reaches `receiver`.
    pub(crate) numbering: Numbering,
}

/// A topic whose frames a client must not silently lose (r17 D6).
pub(crate) fn must_deliver(topic: EventTopic) -> bool {
    MUST_DELIVER.contains(&topic)
}

/// The must-deliver topics among `topics`, once each.
pub(crate) fn must_deliver_in(topics: &[EventTopic]) -> impl Iterator<Item = EventTopic> + '_ {
    MUST_DELIVER
        .into_iter()
        .filter(|topic| topics.contains(topic))
}

/// A numbered frame not yet fanned out.
pub(super) struct Stamped {
    pub(super) seq: u64,
    ordinary: Option<Arc<EventEnvelope>>,
    authority: Arc<EventEnvelope>,
}

impl EventBus {
    /// Join `ring` in one step of the publication order, for a subscription that
    /// replaces one holding the cursors `held`: each counted topic and the `seq` its
    /// next frame must carry. When a held cursor is below its topic's numbering, a
    /// frame the old subscription has not taken was sent before this join, so only
    /// the old ring holds it: there is no join.
    pub(crate) fn join(&self, ring: Ring, held: &[(EventTopic, u64)]) -> Option<Joined> {
        #[cfg(test)]
        super::tests::at(super::tests::Point::Joining, self);
        self.join_in(&self.lifecycle(), ring, held)
    }

    pub(super) fn join_in(
        &self,
        lifecycle: &Option<Lifecycle>,
        ring: Ring,
        held: &[(EventTopic, u64)],
    ) -> Option<Joined> {
        #[cfg(test)]
        super::tests::at(super::tests::Point::Read, self);
        let numbering = self.numbering();
        if held
            .iter()
            .any(|&(topic, next)| next < numbering.next(topic))
        {
            return None;
        }
        let (receiver, status) = match ring {
            Ring::Ordinary => (self.subscribe(), None),
            Ring::OrdinaryWithStatus => (
                self.subscribe(),
                lifecycle.as_ref().map(|current| self.snapshot(current)),
            ),
            Ring::Authority => (self.inner.authority.subscribe(), None),
        };
        Some(Joined {
            receiver,
            status,
            numbering,
        })
    }

    /// How many items `receiver` still holds and where the numbering stands, read
    /// with no must-deliver frame numbered or sent in between.
    pub(crate) fn mark(
        &self,
        receiver: &broadcast::Receiver<Arc<EventEnvelope>>,
    ) -> (usize, Numbering) {
        let _order = self.lifecycle();
        self.mark_in(receiver)
    }

    pub(super) fn mark_in(
        &self,
        receiver: &broadcast::Receiver<Arc<EventEnvelope>>,
    ) -> (usize, Numbering) {
        #[cfg(test)]
        super::tests::at(super::tests::Point::Read, self);
        (receiver.len(), self.numbering())
    }

    fn numbering(&self) -> Numbering {
        Numbering(MUST_DELIVER.map(|topic| self.next_seq(topic)))
    }

    pub(super) fn send(
        &self,
        event: Event,
        audience: EventAudience,
        lifecycle: bool,
        provisional: bool,
    ) -> u64 {
        let stamped = self.stamp(event, audience, lifecycle, provisional);
        #[cfg(test)]
        super::tests::at(super::tests::Point::NumberedNotSent, self);
        self.fanout(stamped)
    }

    pub(super) fn fanout(&self, stamped: Stamped) -> u64 {
        if let Some(ordinary) = stamped.ordinary {
            let _ = self.inner.sender.send(ordinary);
        }
        let _ = self.inner.authority.send(stamped.authority);
        #[cfg(test)]
        super::tests::at(super::tests::Point::FannedOut, self);
        stamped.seq
    }

    pub(super) fn stamp(
        &self,
        mut event: Event,
        audience: EventAudience,
        lifecycle: bool,
        provisional: bool,
    ) -> Stamped {
        let counter = &self.inner.seqs[topic_index(event.topic())];
        // An authority-only frame takes no status `seq`, so every other view
        // numbers its frames exactly as before; it is ordered by `authority_seq`.
        let authority_only = audience == EventAudience::Authority;
        let seq = if authority_only {
            counter.load(Ordering::Relaxed)
        } else {
            counter.fetch_add(1, Ordering::Relaxed)
        };
        event.set_seq(seq);
        let mut envelope = EventEnvelope::new(event);
        envelope.audience = audience;
        envelope.lifecycle = lifecycle;
        if lifecycle {
            envelope.take_authority_capture_transition();
            envelope.authority_seq = self.inner.authority_seq.fetch_add(1, Ordering::Relaxed);
        }
        if let Event::Status { active_encode, .. } = &mut envelope.params {
            if let Some(encode) = provisional.then(|| active_encode.take()).flatten() {
                // Clone the edge without cloning the encode we must withhold.
                let authority = Arc::new(envelope.clone());
                if let Event::Status { active_encode, .. } = &mut envelope.params {
                    *active_encode = Some(encode);
                }
                return Stamped {
                    seq,
                    ordinary: Some(Arc::new(envelope)),
                    authority,
                };
            }
        }
        let envelope = Arc::new(envelope);
        Stamped {
            seq,
            ordinary: (!authority_only).then(|| Arc::clone(&envelope)),
            authority: envelope,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
    use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::net::UnixStream;

    use super::super::tests::{hook, unhook, Point};
    use super::*;
    use crate::engine::EngineControl;
    use crate::error::{EngineError, ProcessErrorCode, ProcessErrorSource};
    use crate::events::Event;
    use crate::messages::{
        GetCapabilitiesResult, ListDevicesParams, ListDevicesResult, PreviewSessionParams,
        PreviewSessionResult, ReloadConfigParams, ReloadConfigResult, SetBitrateParams,
        SetBitrateResult, StartParams, StartResult, StopParams, StopResult, SwitchAudioParams,
        SwitchAudioResult, SwitchInputParams, SwitchInputResult,
    };
    use crate::server::{bind_at, IpcServer};

    impl EventBus {
        fn try_join(&self, ring: Ring) -> Option<Joined> {
            let lifecycle = self.inner.lifecycle.try_lock().ok()?;
            self.join_in(&lifecycle, ring, &[])
        }

        fn try_mark(
            &self,
            receiver: &broadcast::Receiver<Arc<EventEnvelope>>,
        ) -> Option<(usize, Numbering)> {
            let _order = self.inner.lifecycle.try_lock().ok()?;
            Some(self.mark_in(receiver))
        }
    }

    fn joined(bus: &EventBus) -> Joined {
        bus.join(Ring::Authority, &[]).expect("a first join")
    }

    fn error_event() -> Event {
        Event::Error {
            seq: 0,
            code: ProcessErrorCode::CaptureVideoError,
            source: ProcessErrorSource::Engine,
            reason: Some("terminal".into()),
            selected: false,
            capture_cause: None,
        }
    }

    /// A counted frame published while a resubscribe's join runs is never dropped:
    /// either the join refuses, because only the old ring holds the frame, or the
    /// new ring has it. The seam publishes where round 1's check and join split.
    /// Supplemental: the socket-level test below is the primary regression proof.
    #[test]
    fn a_counted_frame_published_while_a_resubscribe_joins_is_never_dropped() {
        let bus = EventBus::new();
        let old = joined(&bus);
        let held = [(EventTopic::Error, old.numbering.next(EventTopic::Error))];
        hook(|point, bus| {
            if point == Point::Joining {
                bus.publish(error_event());
            }
        });
        let rejoined = bus.join(Ring::Authority, &held);
        unhook();
        assert_eq!(
            old.receiver.len(),
            1,
            "fixture: the old ring holds the frame"
        );
        assert!(
            rejoined.is_none(),
            "a resubscribe must not drop a counted frame published while it joins: \
             only the old ring holds it, so the join must refuse"
        );
    }

    /// An engine for a socket test that only subscribes.
    struct Unused;

    fn unused<T>() -> Result<T, EngineError> {
        Err(EngineError::Internal("not used by this test".into()))
    }

    #[async_trait::async_trait]
    impl EngineControl for Unused {
        async fn start(&self, _: StartParams) -> Result<StartResult, EngineError> {
            unused()
        }
        async fn stop(&self, _: Option<StopParams>) -> Result<StopResult, EngineError> {
            unused()
        }
        async fn reload_config(
            &self,
            _: ReloadConfigParams,
        ) -> Result<ReloadConfigResult, EngineError> {
            unused()
        }
        async fn set_bitrate(&self, _: SetBitrateParams) -> Result<SetBitrateResult, EngineError> {
            unused()
        }
        async fn switch_input(
            &self,
            _: SwitchInputParams,
        ) -> Result<SwitchInputResult, EngineError> {
            unused()
        }
        async fn switch_audio(
            &self,
            _: SwitchAudioParams,
        ) -> Result<SwitchAudioResult, EngineError> {
            unused()
        }
        async fn list_devices(
            &self,
            _: Option<ListDevicesParams>,
        ) -> Result<ListDevicesResult, EngineError> {
            unused()
        }
        async fn preview_session(
            &self,
            _: PreviewSessionParams,
        ) -> Result<PreviewSessionResult, EngineError> {
            unused()
        }
        async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, EngineError> {
            unused()
        }
    }

    async fn send(write: &mut OwnedWriteHalf, value: Value) {
        let mut line = value.to_string();
        line.push('\n');
        write.write_all(line.as_bytes()).await.expect("write");
    }

    async fn next(lines: &mut Lines<BufReader<OwnedReadHalf>>) -> Option<Value> {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("read timed out")
            .expect("read")?;
        Some(serde_json::from_str(&line).expect("one JSON value per line"))
    }

    /// The same through a socket. The test's one worker also serves the connection,
    /// so the hook publishes inside the server's own resubscribe: the server closes
    /// the connection rather than reply with a ring that lacks the frame.
    #[tokio::test]
    async fn a_socket_resubscribe_never_drops_a_counted_frame_published_as_it_joins() {
        let path = std::env::temp_dir().join(format!("cs-rejoin-{}.sock", std::process::id()));
        let server = IpcServer::with_default_handshake(Arc::new(Unused));
        let bus = server.event_bus();
        bus.initialize_lifecycle();
        let serving = tokio::spawn(server.serve(bind_at(&path).expect("bind")));
        let (read, mut write) = UnixStream::connect(&path)
            .await
            .expect("connect")
            .into_split();
        let mut lines = BufReader::new(read).lines();
        let hello = json!({"protocol": "cerastream-ipc/1", "client": "itest/1"});
        send(
            &mut write,
            json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": hello}),
        )
        .await;
        assert!(next(&mut lines)
            .await
            .expect("hello")
            .get("result")
            .is_some());
        let params = json!({"topics": ["status", "error"], "snapshot": true, "authority": true});
        let subscribe =
            json!({"jsonrpc": "2.0", "id": 2, "method": "subscribe-events", "params": params});
        send(&mut write, subscribe.clone()).await;
        assert!(next(&mut lines)
            .await
            .expect("reply")
            .get("result")
            .is_some());
        assert_eq!(
            next(&mut lines).await.expect("snapshot")["params"]["snapshot"],
            true
        );

        hook(|point, bus| {
            if point == Point::Joining {
                bus.publish(error_event());
            }
        });
        send(&mut write, subscribe).await;
        let after = next(&mut lines).await;
        unhook();
        serving.abort();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            after, None,
            "a socket resubscribe must not drop a counted frame published as it joins: \
             the server closes the connection instead"
        );
    }

    // Telemetry runs outside the engine lock. It must respect the publication
    // order too, or it can split a config-change result from its program status.
    #[test]
    fn independent_telemetry_uses_the_publication_order() {
        let bus = EventBus::new();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&seen);
        hook(move |point, bus| {
            if point == Point::NumberedNotSent {
                record
                    .borrow_mut()
                    .push(bus.inner.lifecycle.try_lock().is_err());
            }
        });
        bus.publish(Event::Bitrate {
            seq: 0,
            current_bitrate: 4000,
            max_bitrate: 6000,
        });
        unhook();
        assert_eq!(*seen.borrow(), [true]);
    }

    /// Architecture guard, not a delivery proof: a must-deliver frame is numbered and
    /// sent in one step of the publication order, so no join or lag mark can take
    /// that lock between its number and its send.
    #[test]
    fn no_join_or_lag_mark_fits_between_numbering_a_must_deliver_frame_and_sending_it() {
        let bus = EventBus::new();
        let watcher = joined(&bus).receiver;
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&seen);
        hook(move |point, bus| {
            if point == Point::NumberedNotSent {
                let joined = bus.try_join(Ring::Authority).is_some();
                let marked = bus.try_mark(&watcher).is_some();
                record.borrow_mut().push((joined, marked));
            }
        });
        bus.publish(error_event());
        unhook();
        assert_eq!(
            *seen.borrow(),
            [(false, false)],
            "neither a join nor a lag mark may fit between numbering a must-deliver frame and sending it"
        );

        let joined = joined(&bus);
        assert_eq!(joined.numbering.next(EventTopic::Error), 1);
        assert!(
            joined.receiver.is_empty(),
            "a frame numbered before the join went out before it"
        );
    }

    /// Architecture guard, not a delivery proof: a socket's join and lag mark read
    /// the ring and the numbering with the publication-order lock held.
    #[test]
    fn a_join_and_a_lag_mark_read_inside_the_publication_order() {
        let bus = EventBus::new();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&seen);
        hook(move |point, bus| {
            if point == Point::Read {
                record
                    .borrow_mut()
                    .push(bus.inner.lifecycle.try_lock().is_err());
            }
        });
        let joined = joined(&bus);
        let _ = bus.mark(&joined.receiver);
        unhook();
        assert_eq!(
            *seen.borrow(),
            [true, true],
            "a join and a lag mark must read inside the publication order"
        );
    }
}
