//! NDJSON wire protocol: one JSON object per line over the plugin socketpair.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Events a plugin may declare in its manifest and subscribe to.
pub const KNOWN_EVENTS: [&str; 9] = [
    "workspace.created",
    "workspace.ended",
    "process.state",
    "output.available",
    "plugin.registered",
    "plugin.disconnected",
    "grant.changed",
    "tick",
    "config.changed",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    UnknownMethod,
    CapabilityDenied,
    ConsentRequired,
    NotFound,
    Conflict,
    Timeout,
    Unavailable,
    VersionMismatch,
    MessageTooLarge,
    Internal,
}

impl ErrorCode {
    pub fn retryable(self) -> bool {
        matches!(self, Self::Timeout | Self::Unavailable)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl RpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: code.retryable(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// A message with no `id` (event, shutdown, cancel); never answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, error: RpcError) -> Self {
        Self {
            id,
            result: None,
            error: Some(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Message {
    Request(Request),
    Notification(Notification),
    Response(Response),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("message exceeds {MAX_LINE_BYTES} bytes")]
    TooLarge,
    #[error("invalid message: {0}")]
    Invalid(String),
}

impl ProtocolError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::TooLarge => ErrorCode::MessageTooLarge,
            Self::Invalid(_) => ErrorCode::InvalidRequest,
        }
    }
}

/// Serialize one message as a newline-terminated line.
pub fn encode<T: Serialize>(msg: &T) -> Result<String, ProtocolError> {
    let mut line = serde_json::to_string(msg).map_err(|e| ProtocolError::Invalid(e.to_string()))?;
    line.push('\n');
    if !line_fits(line.len() - 1) {
        return Err(ProtocolError::TooLarge);
    }
    Ok(line)
}

/// Bounded-read helper: true if a line of this length (without newline) is acceptable.
pub fn line_fits(len: usize) -> bool {
    len < MAX_LINE_BYTES
}

fn from_value<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, ProtocolError> {
    serde_json::from_value(v).map_err(|e| ProtocolError::Invalid(e.to_string()))
}

/// Parse one line. A message with an `id` is a request (has `method`) or a response
/// (exactly one of `result` / `error`); a bad `id` is an error, never a notification.
pub fn decode(line: &str) -> Result<Message, ProtocolError> {
    let invalid = |m: &str| ProtocolError::Invalid(m.to_string());
    if !line_fits(line.trim_end_matches('\n').len()) {
        return Err(ProtocolError::TooLarge);
    }
    let v: Value =
        serde_json::from_str(line.trim_end()).map_err(|e| ProtocolError::Invalid(e.to_string()))?;
    let obj = v
        .as_object()
        .ok_or_else(|| invalid("message must be a JSON object"))?;
    let Some(id) = obj.get("id") else {
        return Ok(Message::Notification(from_value(v)?));
    };
    let id = id
        .as_u64()
        .ok_or_else(|| invalid("id must be an unsigned integer"))?;
    if obj.contains_key("method") {
        return Ok(Message::Request(from_value(v)?));
    }
    match (obj.get("result"), obj.get("error")) {
        (Some(result), None) => Ok(Message::Response(Response::ok(id, result.clone()))),
        (None, Some(error)) => Ok(Message::Response(Response::err(
            id,
            from_value(error.clone())?,
        ))),
        _ => Err(invalid("response needs exactly one of result or error")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn golden_envelopes() {
        let req = Request {
            id: 7,
            method: "process.input".into(),
            params: json!({"service": "web"}),
        };
        assert_eq!(
            encode(&req).unwrap(),
            "{\"id\":7,\"method\":\"process.input\",\"params\":{\"service\":\"web\"}}\n"
        );
        let ok = Response::ok(7, json!({"accepted": true}));
        assert_eq!(
            encode(&ok).unwrap(),
            "{\"id\":7,\"result\":{\"accepted\":true}}\n"
        );
        let err = Response::err(7, RpcError::new(ErrorCode::CapabilityDenied, "no"));
        assert_eq!(
            encode(&err).unwrap(),
            "{\"id\":7,\"error\":{\"code\":\"capability_denied\",\"message\":\"no\",\"retryable\":false}}\n"
        );
        let note = Notification {
            method: "shutdown".into(),
            params: Value::Null,
        };
        assert_eq!(encode(&note).unwrap(), "{\"method\":\"shutdown\"}\n");
    }

    #[test]
    fn decode_distinguishes_message_kinds() {
        assert!(matches!(
            decode(r#"{"id":1,"method":"register"}"#),
            Ok(Message::Request(_))
        ));
        assert!(matches!(
            decode(r#"{"method":"event","params":{"type":"tick"}}"#),
            Ok(Message::Notification(_))
        ));
        assert!(matches!(
            decode(r#"{"id":1,"result":{}}"#),
            Ok(Message::Response(_))
        ));
    }

    #[test]
    fn decode_rejects_bad_input() {
        assert!(decode("not json").is_err());
        assert!(decode(r#"{"id":1}"#).is_err());
        assert!(decode(
            r#"{"id":1,"result":1,"error":{"code":"internal","message":"x","retryable":false}}"#
        )
        .is_err());
        let big = format!("{{\"method\":\"{}\"}}", "a".repeat(MAX_LINE_BYTES));
        assert_eq!(decode(&big), Err(ProtocolError::TooLarge));
        assert_eq!(ProtocolError::TooLarge.code(), ErrorCode::MessageTooLarge);
    }

    #[test]
    fn null_results_round_trip_and_bad_ids_are_not_notifications() {
        let ok = Response::ok(3, Value::Null);
        assert_eq!(
            decode(&encode(&ok).unwrap()).unwrap(),
            Message::Response(ok)
        );
        for bad in [
            r#"{"id":"abc","method":"x"}"#,
            r#"{"id":-1,"method":"x"}"#,
            r#"{"id":1.5,"method":"x"}"#,
            r#"{"id":"a","result":1}"#,
        ] {
            assert!(decode(bad).is_err(), "{bad}");
        }
        assert!(decode(r#"{"id":1,"method":"x","params":[1]}"#).is_ok());
        assert!(decode("[1]").is_err());
    }

    #[test]
    fn every_error_code_has_a_stable_wire_name() {
        let all = [
            (ErrorCode::InvalidRequest, "invalid_request"),
            (ErrorCode::UnknownMethod, "unknown_method"),
            (ErrorCode::CapabilityDenied, "capability_denied"),
            (ErrorCode::ConsentRequired, "consent_required"),
            (ErrorCode::NotFound, "not_found"),
            (ErrorCode::Conflict, "conflict"),
            (ErrorCode::Timeout, "timeout"),
            (ErrorCode::Unavailable, "unavailable"),
            (ErrorCode::VersionMismatch, "version_mismatch"),
            (ErrorCode::MessageTooLarge, "message_too_large"),
            (ErrorCode::Internal, "internal"),
        ];
        for (code, name) in all {
            assert_eq!(serde_json::to_value(code).unwrap(), name);
        }
    }

    #[test]
    fn only_timeouts_and_unavailable_are_retryable() {
        assert!(RpcError::new(ErrorCode::Timeout, "").retryable);
        assert!(!RpcError::new(ErrorCode::Conflict, "").retryable);
    }
}
