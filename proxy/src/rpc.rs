//! Lean RPC session envelopes and reference ownership, independent of rendering.

use crate::lsp::{self, Cursor, ResponseError};
use crate::shared::Shared;
use serde_json::{Value, json};
use std::time::Duration;

pub const KEEP_ALIVE: Duration = Duration::from_secs(10);
/// Rotate a session if cancelled calls never answer, bounding routing metadata.
pub const MAX_DISCARDED: usize = 64;

/// Lean uses this option to retain expression, goal and trace embeds in message
/// RPCs. The proxy renders widget text alternatives; it does not run JavaScript.
pub fn announce(params: &mut Value) {
    let Some(params) = params.as_object_mut() else {
        return;
    };
    let options = params
        .entry("initializationOptions")
        .or_insert_with(|| json!({}));
    if !options.is_object() {
        *options = json!({});
    }
    options["hasWidgets"] = Value::Bool(true);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub uri: String,
    pub id: String,
}

impl Session {
    pub fn connected(uri: String, result: Value) -> Result<Self, ResponseError> {
        let id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ResponseError::invalid("Invalid Lean RPC session id"))?;
        Ok(Self {
            uri,
            id: id.to_owned(),
        })
    }

    pub fn call(&self, cursor: &Cursor, method: &str) -> Value {
        self.call_with(cursor, method, cursor.params())
    }

    pub fn call_with(&self, cursor: &Cursor, method: &str, arguments: Value) -> Value {
        let mut params = cursor.params();
        params["sessionId"] = json!(self.id);
        params["method"] = json!(method);
        params["params"] = arguments;
        params
    }

    pub fn keep_alive(&self, shared: &Shared) {
        shared.send_server(&lsp::notification(
            "$/lean/rpc/keepAlive",
            json!({"uri": self.uri, "sessionId": self.id}),
        ));
    }
}

/// One lease per received result. Duplicate references must be released repeatedly:
/// Lean increments its reference count for every serialization, not every unique id.
pub struct References {
    session: Session,
    refs: Vec<Value>,
}

impl References {
    pub fn new(session: Session, value: &Value) -> Self {
        let mut refs = Vec::new();
        collect(value, &mut refs);
        Self { session, refs }
    }

    pub fn release(self, shared: &Shared) {
        if !self.refs.is_empty() {
            shared.send_server(&lsp::notification(
                "$/lean/rpc/release",
                json!({
                    "uri": self.session.uri, "sessionId": self.session.id, "refs": self.refs,
                }),
            ));
        }
    }
}

fn collect(value: &Value, refs: &mut Vec<Value>) {
    match value {
        Value::Object(object) => {
            if object.len() == 1
                && ["p", "__rpcref"]
                    .iter()
                    .any(|key| object.get(*key).is_some_and(Value::is_string))
            {
                refs.push(value.clone());
            } else {
                for child in object.values() {
                    collect(child, refs);
                }
            }
        }
        Value::Array(values) => {
            for child in values {
                collect(child, refs);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_messages_are_negotiated_without_overwriting_other_options() {
        for options in [Value::Null, json!({"hasWidgets":false, "editDelay":123})] {
            let mut params = json!({"initializationOptions":options,
                "capabilities":{"lean":{"rpcWireFormat":"v1"}}});
            announce(&mut params);
            assert_eq!(params["initializationOptions"]["hasWidgets"], true);
            assert_eq!(params["capabilities"]["lean"]["rpcWireFormat"], "v1");
            if !options.is_null() {
                assert_eq!(params["initializationOptions"]["editDelay"], 123);
            }
        }
    }

    #[test]
    fn preserves_reference_multiplicity_and_both_wire_formats() {
        let value = json!([{"p":"1"}, {"nested": [{"p":"1"}, {"__rpcref":"2"}]},
            {"p":"ordinary field", "text":"not a reference"}]);
        let mut refs = Vec::new();
        collect(&value, &mut refs);
        assert_eq!(
            refs,
            vec![json!({"p":"1"}), json!({"p":"1"}), json!({"__rpcref":"2"})]
        );
    }

    #[test]
    fn session_ids_remain_strings_and_calls_include_inner_position() {
        let session = Session::connected(
            "file:///A.lean".into(),
            json!({"sessionId":"18446744073709551615"}),
        )
        .unwrap();
        let cursor = Cursor {
            uri: session.uri.clone(),
            pos: lsp::Position {
                line: 2,
                character: 8,
            },
        };
        let params = session.call(&cursor, "Lean.Widget.getInteractiveGoals");
        assert_eq!(params["sessionId"], "18446744073709551615");
        assert_eq!(params["params"], cursor.params());
        assert_eq!(params["position"], cursor.pos.to_json());
        assert!(Session::connected(session.uri, json!({"sessionId": 123})).is_err());
    }
}
