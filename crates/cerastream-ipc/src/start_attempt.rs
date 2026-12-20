//! Connection identity and wire-only Start metadata. Media config stays separate.

use std::num::NonZeroU64;
use std::sync::Mutex;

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
    pub(crate) fn next() -> Option<Self> {
        static LAST: Mutex<u64> = Mutex::new(0);
        let mut last = LAST.lock().ok()?;
        *last = last.checked_add(1)?;
        Some(Self(*last))
    }
}

/// A positive issuance sequence, opaque to clients and scoped to hello.instance_id.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PrepareHandle(pub NonZeroU64);

impl TryFrom<String> for PrepareHandle {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        const INVALID: &str = "expected a canonical positive prepare_handle";
        let sequence = value.parse::<NonZeroU64>().map_err(|_| INVALID)?;
        if sequence.to_string() != value {
            return Err(INVALID);
        }
        Ok(Self(sequence))
    }
}

impl From<PrepareHandle> for String {
    fn from(handle: PrepareHandle) -> Self {
        handle.0.to_string()
    }
}

/// Only the keyed form has params. Omitted params retain legacy behavior.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareStartParams {
    pub prepare_handle: PrepareHandle,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FencePrepare {
    #[serde(deserialize_with = "hello_instance")]
    pub instance_id: uuid::Uuid,
    pub prepare_handle: PrepareHandle,
}

fn hello_instance<'de, D: Deserializer<'de>>(de: D) -> Result<uuid::Uuid, D::Error> {
    let text = String::deserialize(de)?;
    let id = text
        .parse::<uuid::Uuid>()
        .map_err(serde::de::Error::custom)?;
    if id.get_version_num() != 4 || id.to_string() != text {
        return Err(serde::de::Error::custom("expected hello.instance_id"));
    }
    Ok(id)
}

/// This receipt concerns the reservation only, never an admitted stream.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum FencePrepareResult {
    Fenced {
        instance_id: uuid::Uuid,
        prepare_handle: PrepareHandle,
    },
}

impl FencePrepare {
    #[must_use]
    pub fn fenced(self) -> FencePrepareResult {
        FencePrepareResult::Fenced {
            instance_id: self.instance_id,
            prepare_handle: self.prepare_handle,
        }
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
