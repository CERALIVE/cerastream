//! Connection identity and wire-only Start metadata. Media config stays separate.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Deserializer, Serialize};

use crate::messages::{StartParams, StartResult};

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StartAttemptId(String);

impl TryFrom<String> for StartAttemptId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = value.len() == 36
            && value.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                14 => b == b'4',
                19 => matches!(b.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
                _ => b.is_ascii_hexdigit(),
            });
        if !valid {
            return Err("attempt_id must be a UUIDv4");
        }
        Ok(Self(value))
    }
}

impl From<StartAttemptId> for String {
    fn from(value: StartAttemptId) -> Self {
        value.0
    }
}

/// Process-local identity for a physical IPC connection, never sent on the wire.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StartConnection(u64);

impl StartConnection {
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct StartRequest {
    #[serde(flatten)]
    pub config: StartParams,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_attempt"
    )]
    pub attempt_id: Option<StartAttemptId>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct VerifiedStartRequest {
    #[serde(flatten)]
    pub config: StartParams,
    pub attempt_id: StartAttemptId,
    pub mic_route_proofs: Vec<String>,
}

fn present_attempt<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<StartAttemptId>, D::Error> {
    StartAttemptId::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrepareStartResult {
    pub attempt_id: StartAttemptId,
    pub expires_in_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptStartResult {
    #[serde(flatten)]
    pub started: StartResult,
    pub attempt_id: StartAttemptId,
}

/// Cancel request and successful result carry only the target ID, not device state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CancelStart {
    pub attempt_id: StartAttemptId,
}
