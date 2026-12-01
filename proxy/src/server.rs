//! Lean → Zed direction.
//!
//! Every message is forwarded except responses to the proxy's own requests (routed
//! to their consumer) and hover responses held back to merge in the tactic state.

use crate::abbrev::completion;
use crate::commands;
use crate::framing;
use crate::hover::{self, HoverWait};
use crate::lsp::{Diagnostic, response_result, text_document_uri};
use crate::rpc::References;
use crate::shared::{Event, Pending, Shared};
use crate::status;
use serde_json::Value;
use std::io::{self, BufReader, Read};

pub fn forward(shared: &Shared, input: impl Read) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    while let Some(msg) = framing::read_message(&mut reader)? {
        if let Some(id) = msg.response_id() {
            let (initialize, pending) = {
                let mut state = shared.state();
                let initialize = state.initialize_request.take_if(|request| request.id == id);
                (initialize, state.pending.remove(&id))
            };
            if let Some(initialize) = initialize {
                let mut response = msg.value();
                if initialize.completions {
                    completion::announce(&mut response);
                }
                if initialize.view_commands {
                    commands::announce(&mut response, shared.config.infoview);
                }
                shared.send_client(&response);
                continue;
            }
            if let Some(pending) = pending {
                let result = response_result(msg.value());
                match pending {
                    Pending::Goal(kind) => shared.event(Event::Goal {
                        id,
                        kind,
                        result,
                        session: None,
                    }),
                    Pending::RpcConnect(uri) => shared.event(Event::Connected { id, uri, result }),
                    Pending::RpcGoal { kind, session } => shared.event(Event::Goal {
                        id,
                        kind,
                        result,
                        session: Some(session),
                    }),
                    Pending::RpcDiagnostics(session) => {
                        shared.event(Event::InteractiveDiagnostics {
                            id,
                            result,
                            session,
                        });
                    }
                    Pending::RpcView(session) => {
                        shared.event(Event::ViewResult {
                            id,
                            result,
                            session,
                        });
                    }
                    Pending::RpcNavigation(session) => {
                        shared.event(Event::NavigationResult {
                            id,
                            result,
                            session,
                        });
                    }
                    Pending::DiscardRpc(session) => {
                        if let Ok(value) = result {
                            References::new(session, &value).release(shared);
                        }
                    }
                    Pending::Hover(client_id) => hover::arrive(
                        shared,
                        client_id,
                        HoverWait::Goal(result.unwrap_or_default()),
                    ),
                }
            } else if shared.owns_request(&id) {
                // Cancellation does not suppress Lean's eventual response.
            } else if hover::is_tracked(shared, &id) {
                hover::arrive(shared, id, HoverWait::Response(msg.value()));
            } else {
                shared.write_client(msg.raw());
            }
            continue;
        }

        match msg.method() {
            Some("textDocument/publishDiagnostics") => {
                if !shared.config.infoview && !shared.config.status {
                    shared.write_client(msg.raw());
                    continue;
                }
                let value = msg.value();
                if shared.config.infoview {
                    on_diagnostics(shared, &value);
                }
                if shared.config.status {
                    shared.send_client(&decorated(shared, value));
                } else {
                    shared.write_client(msg.raw());
                }
            }
            Some("$/lean/fileProgress") => {
                shared.write_client(msg.raw());
                if shared.config.infoview {
                    on_file_progress(shared, &msg.value());
                }
            }
            _ => shared.write_client(msg.raw()),
        }
    }
    Ok(())
}

/// The diagnostics as Zed shows them, with the declaration status.
fn decorated(shared: &Shared, mut msg: Value) -> Value {
    let uri = msg
        .pointer("/params/uri")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let version = msg.pointer("/params/version").and_then(Value::as_i64);
    // Names are looked up only in the text the diagnostics are for.
    // The immutable snapshot lets decoration run without the shared state lock.
    let doc = uri
        .and_then(|uri| shared.state().documents.get(&uri).cloned())
        .filter(|doc| version.is_none_or(|v| v == doc.version));
    status::decorate(&mut msg["params"], doc.as_deref());
    msg
}

fn on_diagnostics(shared: &Shared, msg: &Value) {
    let Some(uri) = msg.pointer("/params/uri").and_then(Value::as_str) else {
        return;
    };
    let uri = uri.to_owned();
    let diagnostics = match msg.pointer("/params/diagnostics").and_then(Value::as_array) {
        Some(diagnostics) => diagnostics
            .iter()
            .filter_map(Diagnostic::from_json)
            .collect(),
        _ => return,
    };
    let version = msg.pointer("/params/version").and_then(Value::as_i64);
    shared.event(Event::Diagnostics {
        uri,
        version,
        diagnostics,
    });
}

fn on_file_progress(shared: &Shared, msg: &Value) {
    let params = &msg["params"];
    let Some(uri) = text_document_uri(params) else {
        return;
    };
    let line = params["processing"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r.pointer("/range/start/line").and_then(Value::as_u64))
        .min();
    shared.event(Event::Progress {
        uri: uri.to_owned(),
        version: params
            .pointer("/textDocument/version")
            .and_then(Value::as_i64),
        line,
        fatal: params["processing"].as_array().is_some_and(|ranges| {
            ranges
                .iter()
                .any(|range| range.get("kind").and_then(Value::as_u64) == Some(2))
        }),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::RequestId;
    use crate::shared::GoalKind;
    use serde_json::json;
    use std::io::{Cursor, Write};
    use std::sync::{Arc, Mutex, mpsc};

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn cancelled_success_and_error_responses_stay_internal() {
        let output = Output::default();
        let shared = Shared::new(
            crate::Config::new("unused.md".into()),
            output.clone(),
            io::sink(),
            mpsc::channel().0,
            mpsc::channel().0,
        );
        let success = shared.request_server(
            "$/lean/plainGoal",
            Value::Null,
            Pending::Goal(GoalKind::Tactic),
        );
        let error = shared.request_server(
            "$/lean/plainGoal",
            Value::Null,
            Pending::Goal(GoalKind::Tactic),
        );
        shared.cancel_server([success.clone(), error.clone()]);
        assert!(shared.state().pending.is_empty());

        let normal = json!({"jsonrpc": "2.0", "id": 42, "result": "client response"});
        let external = json!({"jsonrpc": "2.0", "id": "external-42", "result": null});
        let mut input = Vec::new();
        for msg in [
            json!({"jsonrpc": "2.0", "id": success.to_value(), "result": {"goals": ["old"]}}),
            json!({"jsonrpc": "2.0", "id": error.to_value(), "error": {"code": -32800, "message": "cancelled"}}),
            normal.clone(),
            external.clone(),
        ] {
            framing::write_message(&mut input, &msg).unwrap();
        }
        forward(&shared, Cursor::new(input)).unwrap();
        let bytes = output.0.lock().unwrap().clone();
        let mut reader = Cursor::new(bytes);
        assert_eq!(
            framing::read_message(&mut reader).unwrap().unwrap().value(),
            normal
        );
        assert_eq!(
            framing::read_message(&mut reader).unwrap().unwrap().value(),
            external
        );
        assert!(framing::read_message(&mut reader).unwrap().is_none());
        assert!(!shared.owns_request(&RequestId::own(0)));
        assert!(!shared.owns_request(&RequestId::own(100)));
    }

    #[test]
    fn goal_errors_are_delivered_without_turning_into_null() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::new(
            crate::Config::new("unused.md".into()),
            io::sink(),
            io::sink(),
            tx,
            mpsc::channel().0,
        );
        let id = shared.request_server(
            "$/lean/plainGoal",
            Value::Null,
            Pending::Goal(GoalKind::Tactic),
        );
        let mut input = Vec::new();
        framing::write_message(
            &mut input,
            &json!({"jsonrpc":"2.0", "id":id.to_value(),
            "error":{"code":-32902, "message":"worker crashed"}}),
        )
        .unwrap();
        forward(&shared, Cursor::new(input)).unwrap();
        let Event::Goal {
            result: Err(error), ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected an error event")
        };
        assert!(error.stopped());
        assert_eq!(error.message, "worker crashed");
    }

    #[test]
    fn cancelled_rpc_success_releases_duplicate_references_and_stays_internal() {
        let client = Output::default();
        let server = Output::default();
        let (tx, rx) = mpsc::channel();
        let shared = Shared::new(
            crate::Config::new("unused.md".into()),
            client.clone(),
            server.clone(),
            tx,
            mpsc::channel().0,
        );
        let session = crate::rpc::Session {
            uri: "file:///A.lean".into(),
            id: "123".into(),
        };
        let id = shared.request_server(
            "$/lean/rpc/call",
            Value::Null,
            Pending::RpcGoal {
                kind: GoalKind::Tactic,
                session,
            },
        );
        shared.cancel_server([id.clone()]);
        let mut input = Vec::new();
        framing::write_message(
            &mut input,
            &json!({"jsonrpc":"2.0", "id":id.to_value(),
            "result":{"refs":[{"p":"1"},{"p":"1"},{"__rpcref":"2"}]}}),
        )
        .unwrap();
        forward(&shared, Cursor::new(input)).unwrap();
        assert!(client.0.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
        assert!(shared.state().pending.is_empty());
        let bytes = server.0.lock().unwrap().clone();
        let mut reader = Cursor::new(bytes);
        let mut release = None;
        while let Some(msg) = framing::read_message(&mut reader).unwrap() {
            if msg.method() == Some("$/lean/rpc/release") {
                release = Some(msg.value());
            }
        }
        assert_eq!(
            release.unwrap()["params"]["refs"],
            json!([{"p":"1"},{"p":"1"},{"__rpcref":"2"}])
        );
    }

    #[test]
    fn declaration_names_are_only_read_from_the_matching_version() {
        let shared = Shared::new(
            crate::Config::new("unused.md".into()),
            io::sink(),
            io::sink(),
            mpsc::channel().0,
            mpsc::channel().0,
        );
        let uri = "file:///A.lean";
        shared.state().documents.open(&json!({"textDocument": {
            "uri": uri, "version": 2, "text": "theorem renamed : True := trivial\n",
        }}));
        let mut msg = json!({"params": {"uri": uri, "version": 1, "diagnostics": [{
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
            "message": "Goals accomplished!", "isSilent": true, "leanTags": [2],
        }]}});
        let old_range = msg["params"]["diagnostics"][0]["range"].clone();
        assert_eq!(
            decorated(&shared, msg.clone())["params"]["diagnostics"][0]["range"],
            old_range
        );
        msg["params"]["version"] = json!(2);
        assert_eq!(
            decorated(&shared, msg)["params"]["diagnostics"][0]["range"]["start"]["character"],
            8
        );
    }
}
