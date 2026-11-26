//! Additive pre-Start observation; the result never reserves or opens a route.

use serde::{Deserialize, Serialize};

use crate::messages::AudioConfig;

/// `audio` must be the prospective Start audio, and `network` describes that
/// Start's source. Expected proofs follow effective local leg order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckMicRoutesParams {
    pub audio: AudioConfig,
    pub network: bool,
    pub operation: MicRouteOperation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MicRouteOperation {
    Admit,
    Verify { expected: Vec<String> },
}

impl MicRouteOperation {
    #[must_use]
    pub fn expected(&self) -> Option<&[String]> {
        match self {
            Self::Admit => None,
            Self::Verify { expected } => Some(expected),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckMicRoutesResult {
    NotRequired,
    Checked { proofs: Vec<String> },
    Unavailable,
    Ambiguous,
    Mismatch,
}

#[must_use]
pub fn valid_proof(proof: &str) -> bool {
    proof.strip_prefix("mic-report-v1:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
