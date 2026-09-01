//! JSON-RPC 2.0 envelope, newline-delimited over the control UDS (ADR-0002 §2).
//!
//! These types mirror `bindings/typescript/src/envelope.ts`. The JSON shape on
//! the wire is the contract — not any Rust type — so the (de)serialization here is
//! held to the TS Zod schemas by the conformance fixtures (`tests/conformance.rs`).

use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::RpcErrorCode;

/// The literal `"2.0"` JSON-RPC version tag. Serializes to the string `"2.0"`;
/// deserialization rejects anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JsonRpcV2;

impl Serialize for JsonRpcV2 {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("2.0")
    }
}

impl<'de> Deserialize<'de> for JsonRpcV2 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s == "2.0" {
            Ok(Self)
        } else {
            Err(de::Error::custom(format!(
                "jsonrpc must be \"2.0\", got {s:?}"
            )))
        }
    }
}

/// JSON-RPC request id — a number or a string (`requestId` in the TS bindings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// Numeric id (the common case; CeraUI uses a monotonic counter).
    Number(i64),
    /// String id.
    Str(String),
}

impl From<i64> for RequestId {
    fn from(n: i64) -> Self {
        Self::Number(n)
    }
}

impl From<&str> for RequestId {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

/// A request: client → server (`rpcRequestSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// JSON-RPC version tag — always `"2.0"`.
    pub jsonrpc: JsonRpcV2,
    /// Correlation id echoed back on the matching response.
    pub id: RequestId,
    /// The RPC method name (e.g. `"start"`, `"set-bitrate"`).
    pub method: String,
    /// Method params; absent for parameterless calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// A success response: server → client (`rpcResponseSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// JSON-RPC version tag — always `"2.0"`.
    pub jsonrpc: JsonRpcV2,
    /// The id of the request this responds to.
    pub id: RequestId,
    /// The method's success payload.
    pub result: Value,
}

impl Response {
    /// Build a success response for `id` carrying `result`.
    #[must_use]
    pub fn new(id: RequestId, result: Value) -> Self {
        Self {
            jsonrpc: JsonRpcV2,
            id,
            result,
        }
    }
}

/// The `error` member of an error response (`rpcErrorSchema.error`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcErrorObject {
    /// Numeric JSON-RPC code (application range or a reserved code).
    pub code: i32,
    /// Human-readable message.
    pub message: String,
    /// Stable string `data.code` (+ optional extra fields via passthrough).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// An error response: server → client (`rpcErrorSchema`). `id` is nullable — a
/// parse error with no recoverable id serializes `"id": null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// JSON-RPC version tag — always `"2.0"`.
    pub jsonrpc: JsonRpcV2,
    /// The id of the failed request, or `null` when none could be recovered.
    pub id: Option<RequestId>,
    /// The error code, message, and optional data.
    pub error: RpcErrorObject,
}

impl ErrorResponse {
    /// Build an application Tier-1 error response from a typed [`RpcErrorCode`].
    #[must_use]
    pub fn application(
        id: Option<RequestId>,
        code: RpcErrorCode,
        message: impl Into<String>,
        extra_data: Option<Value>,
    ) -> Self {
        let mut data = match extra_data {
            Some(Value::Object(data)) => data,
            Some(_) | None => serde_json::Map::new(),
        };
        data.insert("code".to_string(), Value::String(code.as_str().to_string()));
        Self {
            jsonrpc: JsonRpcV2,
            id,
            error: RpcErrorObject {
                code: code.numeric(),
                message: message.into(),
                data: Some(Value::Object(data)),
            },
        }
    }

    /// Build a reserved-range protocol error (parse/handshake) with a descriptive
    /// `data.code` string that is intentionally outside the frozen Tier-1 enum.
    #[must_use]
    pub fn protocol(
        id: Option<RequestId>,
        numeric: i32,
        data_code: &str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            jsonrpc: JsonRpcV2,
            id,
            error: RpcErrorObject {
                code: numeric,
                message: message.into(),
                data: Some(serde_json::json!({ "code": data_code })),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{PARSE_ERROR_NUMERIC, PROTOCOL_PARSE_ERROR};

    #[test]
    fn jsonrpc_tag_round_trips_and_rejects_bad_version() {
        let req: Request = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":7,"method":"set-bitrate","params":{"max_bitrate":6000}}"#,
        )
        .unwrap();
        assert_eq!(req.method, "set-bitrate");
        assert_eq!(req.id, RequestId::Number(7));

        let bad: Result<Request, _> =
            serde_json::from_str(r#"{"jsonrpc":"1.0","id":1,"method":"stop"}"#);
        assert!(bad.is_err(), "must reject jsonrpc != 2.0");
    }

    #[test]
    fn request_id_accepts_number_or_string() {
        let n: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":42,"method":"stop"}"#).unwrap();
        assert_eq!(n.id, RequestId::Number(42));
        let s: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":"abc","method":"stop"}"#).unwrap();
        assert_eq!(s.id, RequestId::Str("abc".into()));
    }

    #[test]
    fn request_omits_params_when_absent() {
        let req: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"method":"stop"}"#).unwrap();
        assert!(req.params.is_none());
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("params"), "absent params must not serialize");
    }

    #[test]
    fn success_response_shape() {
        let resp = Response::new(RequestId::Number(7), serde_json::json!({"state": "idle"}));
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 7);
        assert_eq!(json["result"]["state"], "idle");
        assert!(json.get("error").is_none());
    }

    #[test]
    fn application_error_carries_numeric_and_string_code() {
        let err = ErrorResponse::application(
            Some(RequestId::Number(7)),
            RpcErrorCode::BitrateOutOfRange,
            "bitrate out of range",
            None,
        );
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["error"]["code"], -32004);
        assert_eq!(
            json["error"]["data"]["code"],
            "cerastream.bitrate.out_of_range"
        );
    }

    #[test]
    fn protocol_parse_error_has_null_id_and_reserved_code() {
        let err = ErrorResponse::protocol(
            None,
            PARSE_ERROR_NUMERIC,
            PROTOCOL_PARSE_ERROR,
            "Parse error",
        );
        let json = serde_json::to_value(&err).unwrap();
        assert!(json["id"].is_null(), "id must serialize as null");
        assert_eq!(json["error"]["code"], -32700);
        assert_eq!(
            json["error"]["data"]["code"],
            "cerastream.protocol.parse_error"
        );
    }
}
