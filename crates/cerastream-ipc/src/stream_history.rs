//! The restart-history projection of ordered authority frames.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};

use crate::events::{AuthorityView, StopCause, StopOutcome};
use crate::start_attempt::StartAttemptId;

/// One stream's last published evidence, from a previous engine instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousStream {
    #[serde(deserialize_with = "instance_uuid")]
    pub instance_id: uuid::Uuid,
    pub stream_id: StartAttemptId,
    pub cause: StopCause,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_end"
    )]
    pub end: Option<PreviousStreamEnd>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousStreamEnd {
    pub outcome: StopOutcome,
    pub live_ms: u64,
}

fn instance_uuid<'de, D: Deserializer<'de>>(d: D) -> Result<uuid::Uuid, D::Error> {
    let id = String::from(StartAttemptId::deserialize(d)?);
    id.parse().map_err(serde::de::Error::custom)
}

fn present_end<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PreviousStreamEnd>, D::Error> {
    PreviousStreamEnd::deserialize(d).map(Some)
}

/// Queue endpoint only. Its owner takes it away to close the channel at shutdown.
#[derive(Debug)]
pub struct StreamHistoryPublisher {
    instance_id: uuid::Uuid,
    queue: SyncSender<PreviousStream>,
    dropped: Arc<AtomicU64>,
    shutdown_stream: Option<StartAttemptId>,
}

impl StreamHistoryPublisher {
    pub fn new(queue: SyncSender<PreviousStream>, dropped: Arc<AtomicU64>) -> Self {
        Self {
            instance_id: crate::instance_id(),
            queue,
            dropped,
            shutdown_stream: None,
        }
    }

    pub(crate) fn suppress_shutdown_end(&mut self, stream: StartAttemptId) {
        self.shutdown_stream = Some(stream);
    }

    pub(crate) fn publish(&self, before: &AuthorityView, after: &AuthorityView) {
        let (id, cause, end) = if let Some(end) = after
            .last_end
            .as_ref()
            .filter(|_| before.last_end != after.last_end)
        {
            if end.cause == StopCause::Engine
                && self.shutdown_stream.as_ref() == Some(&end.stream_id)
            {
                return;
            }
            (
                &end.stream_id,
                end.cause,
                Some(PreviousStreamEnd {
                    outcome: end.outcome,
                    live_ms: end.live_ms,
                }),
            )
        } else if let Some((id, cause)) =
            after
                .stream_id
                .as_ref()
                .zip(after.stop_cause)
                .filter(|(id, cause)| {
                    before.stream_id.as_ref().zip(before.stop_cause) != Some((id, *cause))
                })
        {
            (id, cause, None)
        } else {
            return;
        };
        if self
            .queue
            .try_send(PreviousStream {
                instance_id: self.instance_id,
                stream_id: id.clone(),
                cause,
                end,
            })
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}
