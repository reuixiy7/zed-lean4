//! The LSP shapes the proxy works with: request ids, positions, diagnostics, and
//! JSON-RPC envelopes. Everything else is forwarded without being looked at.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;

/// Errors remain distinct from a successful `null` (no information at this position).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseError {
    pub code: i64,
    pub message: String,
}

impl ResponseError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
        }
    }

    pub fn unsupported(&self) -> bool {
        self.code == -32601
    }
    pub fn modified(&self) -> bool {
        matches!(self.code, -32800 | -32801)
    }
    pub fn reconnect(&self) -> bool {
        self.code == -32900
    }
    pub fn stopped(&self) -> bool {
        matches!(self.code, -32901 | -32902)
    }
}

pub type ResponseResult = Result<Value, ResponseError>;

pub fn response_result(mut response: Value) -> ResponseResult {
    if let Some(error) = response.get("error") {
        return Err(ResponseError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Invalid error response from Lean")
                .to_owned(),
        });
    }
    response
        .as_object_mut()
        .and_then(|r| r.remove("result"))
        .ok_or_else(|| ResponseError::invalid("Missing result in Lean response"))
}

/// Prefix of ids of requests sent by the proxy itself, so they never collide with
/// ids chosen by Zed or by the Lean server.
pub const OWN_ID_PREFIX: &str = "infoview-";

/// A JSON-RPC request id (number or string), usable as a map key.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RequestId(String);

impl RequestId {
    pub fn of(id: &Value) -> Self {
        Self(id.to_string())
    }

    pub fn own(n: u64) -> Self {
        Self::of(&Value::String(format!("{OWN_ID_PREFIX}{n}")))
    }

    pub fn to_value(&self) -> Value {
        serde_json::from_str(&self.0).unwrap_or(Value::Null)
    }

    /// Sequence number in the proxy's reserved request-id namespace.
    pub fn own_sequence(&self) -> Option<u64> {
        self.0
            .strip_prefix('"')?
            .strip_prefix(OWN_ID_PREFIX)?
            .strip_suffix('"')?
            .parse()
            .ok()
    }
}

impl fmt::Debug for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A zero-based position; `character` counts UTF-16 code units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub line: u64,
    pub character: u64,
}

impl Position {
    pub fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            line: value.get("line")?.as_u64()?,
            character: value.get("character")?.as_u64()?,
        })
    }

    pub fn to_json(self) -> Value {
        json!({"line": self.line, "character": self.character})
    }
}

/// A document and a position in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub uri: String,
    pub pos: Position,
}

impl Cursor {
    /// `TextDocumentPositionParams`.
    pub fn params(&self) -> Value {
        json!({"textDocument": {"uri": self.uri}, "position": self.pos.to_json()})
    }
}

/// `leanTags` value of the silent message Lean logs for a proved theorem.
pub const LEAN_TAG_GOALS_ACCOMPLISHED: u64 = 2;

/// The `leanTags` of a diagnostic.
pub fn lean_tags(d: &serde_json::Map<String, Value>) -> impl Iterator<Item = u64> + '_ {
    d.get("leanTags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
}

/// The part of a diagnostic the infoview shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub start: Position,
    /// The underline/command position; `start` may instead be fullRange's start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_start: Option<Position>,
    pub end_line: u64,
    pub end_character: u64,
    pub message: String,
    /// Not shown as a regular diagnostic (`isSilent`); only at the cursor.
    pub silent: bool,
    /// Lean's "Goals accomplished!" for a proved theorem.
    pub accomplished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Severity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

impl Diagnostic {
    pub fn from_json(value: &Value) -> Option<Self> {
        // Lean's fullRange is the enclosing command, whereas range can be only
        // an underline. Like the official InfoView, show messages over fullRange.
        let range = value
            .get("fullRange")
            .filter(|range| !range.is_null())
            .or_else(|| value.get("range"))?;
        let start = Position::from_json(range.get("start")?)?;
        let end = Position::from_json(range.get("end")?)?;
        let severity = match value.get("severity").and_then(Value::as_u64) {
            Some(1) => Severity::Error,
            Some(2) => Severity::Warning,
            Some(4) => Severity::Hint,
            _ => Severity::Information,
        };
        let silent = value.get("isSilent").and_then(Value::as_bool) == Some(true);
        let accomplished = value
            .as_object()
            .is_some_and(|d| lean_tags(d).any(|t| t == LEAN_TAG_GOALS_ACCOMPLISHED));
        let message = value.get("message")?.as_str()?.to_owned();
        Some(Self {
            severity,
            start,
            source_start: value.pointer("/range/start").and_then(Position::from_json),
            end_line: end.line,
            end_character: end.character,
            message,
            silent,
            accomplished,
        })
    }

    pub fn covers_line(&self, line: u64) -> bool {
        self.start.line <= line
            && (line < self.end_line
                || (line == self.end_line
                    && (self.end_character > 0 || self.start.line == self.end_line)))
    }
}

pub fn range(start: Position, end: Position) -> Value {
    json!({"start": start.to_json(), "end": end.to_json()})
}

/// `params.textDocument.uri`.
pub fn text_document_uri(params: &Value) -> Option<&str> {
    params.pointer("/textDocument/uri")?.as_str()
}

pub fn request(id: &RequestId, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id.to_value(), "method": method, "params": params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_ids_distinguish_numbers_and_strings() {
        assert_ne!(RequestId::of(&json!(1)), RequestId::of(&json!("1")));
        assert_eq!(RequestId::own(7).to_value(), json!("infoview-7"));
        assert_eq!(RequestId::of(&json!(3)).to_value(), json!(3));
    }

    #[test]
    fn successful_null_is_distinct_from_errors_and_missing_results() {
        assert_eq!(response_result(json!({"result": null})), Ok(Value::Null));
        let error = response_result(json!({"error": {"code": -32801,
            "message": "content changed"}}))
        .unwrap_err();
        assert!(error.modified());
        assert_eq!(error.message, "content changed");
        assert!(response_result(json!({"jsonrpc":"2.0", "id": 1})).is_err());
    }

    #[test]
    fn diagnostic_from_json() {
        let d = json!({"severity": 2, "message": "m",
            "range": {"start": {"line": 1, "character": 2}, "end": {"line": 3, "character": 0}}});
        let d = Diagnostic::from_json(&d).unwrap();
        assert_eq!(d.severity, Severity::Warning);
        assert_eq!(
            d.start,
            Position {
                line: 1,
                character: 2
            }
        );
        assert!(d.covers_line(2) && !d.covers_line(3));
        assert_eq!(d.message, "m");
    }

    #[test]
    fn lean_messages_follow_the_full_command_range_and_exclude_the_next_line() {
        let diag = Diagnostic::from_json(&json!({"message":"unsolved goals",
            "range":{"start":{"line":2,"character":5},"end":{"line":2,"character":8}},
            "fullRange":{"start":{"line":1,"character":0},"end":{"line":5,"character":0}}
        }))
        .unwrap();
        assert_eq!(diag.start.line, 1);
        assert!(diag.covers_line(1));
        assert!(diag.covers_line(4));
        assert!(!diag.covers_line(5));
    }
}
