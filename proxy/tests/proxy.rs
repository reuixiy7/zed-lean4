use lean_proxy::lsp::OWN_ID_PREFIX;
use lean_proxy::{Config, framing, run};
use serde_json::{Value, json};
use std::io::{BufReader, PipeReader, PipeWriter, Read, pipe};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

/// Spawns a thread sending each message read from `input` to the returned channel.
fn messages(input: impl Read + Send + 'static) -> Receiver<Value> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(input);
        while let Ok(Some(msg)) = framing::read_message(&mut reader) {
            if tx.send(msg.value()).is_err() {
                break;
            }
        }
    });
    rx
}

/// A fake Lean server answering just enough requests.
fn fake_server(input: PipeReader, mut output: PipeWriter) {
    let requests = messages(input);
    thread::spawn(move || {
        for msg in requests {
            if msg["method"] == "textDocument/didOpen" {
                let params = &msg["params"]["textDocument"];
                let proved = json!({"range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
                    "severity": 3, "isSilent": true, "leanTags": [2], "message": "Goals accomplished!"});
                let diagnostics = json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                    "params": {"uri": params["uri"], "version": params["version"], "diagnostics": [proved]}});
                framing::write_message(&mut output, &diagnostics).unwrap();
            }
            let Some(id) = msg.get("id").cloned() else {
                continue;
            };
            if msg["method"] == "$/lean/rpc/connect" {
                framing::write_message(
                    &mut output,
                    &json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32601, "message": "method not found"}}),
                )
                .unwrap();
                continue;
            }
            let result = match msg["method"].as_str() {
                // Echoes the capability the proxy adds, so tests can see it arrived.
                Some("initialize") => json!({"capabilities": {"hoverProvider": true,
                    "completionProvider": {"resolveProvider": true, "triggerCharacters": ["."]},
                    "executeCommandProvider": {"commands": ["lean.original"], "workDoneProgress": true}},
                    "silent": msg.pointer("/params/capabilities/lean/silentDiagnosticSupport")}),
                Some("$/lean/plainGoal") => json!({"goals": ["x : Nat\n⊢ x = x"], "rendered": ""}),
                Some("$/lean/plainTermGoal") => json!({"goal": "x = x", "range": {}}),
                Some("textDocument/hover") => {
                    if msg.pointer("/params/position/line") == Some(&json!(1)) {
                        Value::Null
                    } else {
                        json!({"contents": {"kind": "markdown", "value": "HOVER"}})
                    }
                }
                Some("textDocument/completion") => json!([{"label": "nativeLeanCompletion"}]),
                Some("completionItem/resolve") => {
                    let mut item = msg["params"].clone();
                    item["detail"] = json!("resolved by Lean");
                    item
                }
                Some("workspace/executeCommand") => {
                    json!({"from": "Lean", "params": msg["params"]})
                }
                _ => Value::Null,
            };
            let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
            framing::write_message(&mut output, &response).unwrap();
        }
    });
}

/// A proxy in front of the fake server: the client's input and output.
struct Proxy {
    input: PipeWriter,
    output: Receiver<Value>,
}

impl Proxy {
    fn start(config: Config) -> Self {
        Self::start_with(config, fake_server)
    }

    fn start_with<F>(config: Config, server: F) -> Self
    where
        F: FnOnce(PipeReader, PipeWriter) + Send + 'static,
    {
        let (client_in_r, client_in_w) = pipe().unwrap();
        let (client_out_r, client_out_w) = pipe().unwrap();
        let (server_in_r, server_in_w) = pipe().unwrap();
        let (server_out_r, server_out_w) = pipe().unwrap();
        server(server_in_r, server_out_w);
        thread::spawn(move || run(config, client_in_r, client_out_w, server_in_w, server_out_r));
        Self {
            input: client_in_w,
            output: messages(client_out_r),
        }
    }

    fn send(&mut self, messages: impl IntoIterator<Item = Value>) {
        for msg in messages {
            framing::write_message(&mut self.input, &msg).unwrap();
        }
    }

    /// Messages received until `done` holds for the collected list, or the timeout.
    fn receive_until(&self, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + TIMEOUT;
        let mut received = Vec::new();
        while !done(&received) && Instant::now() < deadline {
            if let Ok(msg) = self.output.recv_timeout(Duration::from_millis(50)) {
                received.push(msg);
            }
        }
        received
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lean-proxy-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Polls `path` until its contents satisfy `done`.
fn wait_for_file(path: &PathBuf, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if done(&text) || Instant::now() > deadline {
            return text;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// A fake server implementing the structured Lean InfoView RPCs.
fn structured_server(input: PipeReader, mut output: PipeWriter) {
    let requests = messages(input);
    thread::spawn(move || {
        for msg in requests {
            let method = msg["method"].as_str().unwrap_or_default();
            if method == "textDocument/didOpen" {
                continue;
            }
            if method == "$/lean/rpc/release" {
                let refs = msg.pointer("/params/refs").cloned().unwrap_or_default();
                framing::write_message(
                    &mut output,
                    &json!({"jsonrpc": "2.0", "method": "$/lean/test/release",
                        "params": {"refs": refs}}),
                )
                .unwrap();
                continue;
            }
            if method == "$/lean/plainGoal" {
                framing::write_message(
                    &mut output,
                    &json!({"jsonrpc": "2.0", "method": "$/lean/test/unexpectedPlainGoal"}),
                )
                .unwrap();
                continue;
            }
            if method == "$/lean/rpc/keepAlive" || method == "$/cancelRequest" {
                continue;
            }
            let Some(id) = msg.get("id").cloned() else {
                continue;
            };
            let response = match method {
                "initialize" => {
                    framing::write_message(
                        &mut output,
                        &json!({"jsonrpc": "2.0", "method": "$/lean/test/native",
                            "params": {"message": "structured RPC active"}}),
                    )
                    .unwrap();
                    json!({"jsonrpc": "2.0", "id": id,
                        "result": {"capabilities": {"hoverProvider": true,
                            "executeCommandProvider": {"commands": ["lean.original"]}}}})
                }
                "$/lean/rpc/connect" => json!({"jsonrpc": "2.0", "id": id,
                    "result": {"sessionId": "session-with-a-large-string-id-18446744073709551615"}}),
                "$/lean/rpc/call" => {
                    assert_eq!(
                        msg["params"]["sessionId"],
                        "session-with-a-large-string-id-18446744073709551615"
                    );
                    assert_eq!(
                        msg["params"]["position"],
                        msg["params"]["params"]["position"]
                    );
                    let rpc_method = msg
                        .pointer("/params/method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let line = msg
                        .pointer("/params/params/position/line")
                        .and_then(Value::as_u64)
                        .unwrap_or_default();
                    if rpc_method == "Lean.Widget.getInteractiveTermGoal" && line == 0 {
                        // Leave the term request pending while the primary goal is rendered.
                        thread::sleep(Duration::from_millis(1000));
                    }
                    if rpc_method == "Lean.Widget.getInteractiveGoals" {
                        let (name, ty, reference) = if line == 0 {
                            ("x", "x = x", "primary-ref")
                        } else {
                            ("y", "y = y", "second-primary-ref")
                        };
                        let tagged = json!({"append": [
                            {"tag": [{"info": {"__rpcref": reference}}, {"text": ty}]},
                            {"tag": [{"info": {"__rpcref": reference}}, {"text": ""}]}
                        ]});
                        json!({"jsonrpc": "2.0", "id": id, "result": {"goals": [{
                            "hyps": [{"names": [name], "type": {"text": "Nat"}}],
                            "type": tagged, "goalPrefix": "⊢ ", "mvarId": format!("goal-{line}")
                        }]}})
                    } else {
                        let reference = if line == 0 {
                            "term-ref"
                        } else {
                            "second-term-ref"
                        };
                        json!({"jsonrpc": "2.0", "id": id, "result": {
                            "hyps": [],
                            "type": {"tag": [{"info": {"__rpcref": reference}}, {"text": "Nat"}]},
                            "range": {}, "term": {}
                        }})
                    }
                }
                _ => json!({"jsonrpc": "2.0", "id": id, "result": null}),
            };
            framing::write_message(&mut output, &response).unwrap();
        }
    });
}

#[test]
fn proxies_tracks_cursor_and_writes_goals() {
    let dir = temp_dir("goals");
    let goals_file = dir.join(".lake/InfoView.md");
    let mut proxy = Proxy::start(Config::new(goals_file.clone()));

    let uri = "file:///tmp/A.lean";
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"capabilities": {"window": {"showDocument": {"support": true}}}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen",
               "params": {"textDocument": {"uri": uri, "languageId": "lean4", "version": 1, "text": ""}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentHighlight",
               "params": {"textDocument": {"uri": uri}, "position": {"line": 3, "character": 2}}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "textDocument/hover",
               "params": {"textDocument": {"uri": uri}, "position": {"line": 3, "character": 2}}}),
    ]);
    let received = proxy.receive_until(|r| {
        r.iter().any(|m| m["id"] == 3) && r.iter().any(|m| m["method"] == "window/showDocument")
    });

    let show = received
        .iter()
        .find(|m| m["method"] == "window/showDocument")
        .expect("showDocument request");
    assert!(
        show["params"]["uri"]
            .as_str()
            .unwrap()
            .ends_with("/.lake/InfoView.md")
    );
    assert_eq!(show["params"]["takeFocus"], false);

    let by_id = |id: i64| {
        received
            .iter()
            .find(|m| m["id"] == id && m.get("method").is_none())
    };
    assert!(by_id(1).is_some(), "initialize response forwarded");
    assert!(by_id(2).is_some(), "documentHighlight response forwarded");
    let hover = by_id(3).expect("hover response");
    let value = hover["result"]["contents"]["value"].as_str().unwrap();
    assert!(value.starts_with("HOVER"), "{value}");
    assert!(value.contains("⊢ x = x"), "{value}");

    // No responses to the proxy's own requests leak to the client.
    assert!(received.iter().all(|m| {
        m.get("method").is_some()
            || !m["id"]
                .as_str()
                .is_some_and(|id| id.starts_with(OWN_ID_PREFIX))
    }));

    let text = wait_for_file(&goals_file, |t| t.contains("## Goal"));
    assert!(text.contains("A.lean:4:3"), "{text}");
    assert!(text.contains("x : Nat\n⊢ x = x"), "{text}");
    // The expected type keeps its full local context, so it remains useful
    // even when its target text matches the tactic goal.
    assert!(text.contains("Expected type"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn structured_rpc_renders_primary_goal_before_term_and_releases_references() {
    let dir = temp_dir("structured-rpc");
    let goals_file = dir.join(".lake/InfoView.md");
    let mut config = Config::new(goals_file.clone());
    config.auto_open = false;
    let mut proxy = Proxy::start_with(config, structured_server);
    let uri = "file:///tmp/Structured.lean";
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"window": {"showDocument": {"support": false}}}
        }}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": uri, "languageId": "lean4", "version": 1,
                "text": "example : True := by\n  trivial"}
        }}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentHighlight",
            "params": {"textDocument": {"uri": uri}, "position": {"line": 0, "character": 2}}}),
    ]);
    let initial = proxy.receive_until(|messages| messages.iter().any(|message| message["id"] == 1));
    assert!(
        initial
            .iter()
            .any(|message| message["method"] == "$/lean/test/native")
    );

    // The expected-type request is deliberately delayed by the fake server. The
    // primary structured goal should still be visible while it is outstanding.
    let first = wait_for_file(&goals_file, |text| text.contains("x : Nat"));
    assert!(first.contains("⊢ x = x"), "{first}");
    assert!(!first.contains("Expected type"), "{first}");

    proxy.send([
        json!({"jsonrpc": "2.0", "id": 3, "method": "textDocument/documentHighlight",
        "params": {"textDocument": {"uri": uri}, "position": {"line": 1, "character": 2}}}),
    ]);
    let later = proxy.receive_until(|messages| {
        ["primary-ref", "term-ref"].iter().all(|reference| {
            messages.iter().any(|message| {
                message["method"] == "$/lean/test/release"
                    && message.pointer("/params/refs/0/__rpcref") == Some(&json!(reference))
            })
        })
    });
    let second = wait_for_file(&goals_file, |text| {
        text.contains("y : Nat") && text.contains("Expected type")
    });
    assert!(second.contains("⊢ y = y"), "{second}");
    assert!(second.contains("Expected type"), "{second}");
    let release = later
        .iter()
        .find(|message| {
            message["method"] == "$/lean/test/release"
                && message.pointer("/params/refs/0/__rpcref") == Some(&json!("primary-ref"))
        })
        .expect("release of the first structured goal references");
    assert_eq!(release["params"]["refs"].as_array().unwrap().len(), 2);
    assert!(
        later
            .iter()
            .any(|message| message["method"] == "$/lean/test/release"
                && message.pointer("/params/refs/0/__rpcref") == Some(&json!("term-ref"))),
        "the cancelled request's late result must also release its references: {later:?}"
    );

    let mut all = initial;
    all.extend(later);
    assert!(
        !all.iter()
            .any(|message| message["method"] == "$/lean/test/unexpectedPlainGoal")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Clone, Copy)]
enum DefinitionReply {
    Location,
    Empty,
    Unsupported,
    DeferredFirst,
}

/// Exercises the normal CLI entry point, without a native-view consumer.
fn markdown_navigation_proxy(
    name: &str,
    definition_reply: DefinitionReply,
) -> (Proxy, PathBuf, Receiver<Value>) {
    let dir = temp_dir(name);
    let mut config = Config::new(dir.join(".lake/InfoView.md"));
    config.auto_open = false;
    let (queries, navigation_queries) = mpsc::channel();
    let mut proxy =
        Proxy::start_with(config, move |input, mut output| {
            let requests = messages(input);
            thread::spawn(move || {
                let mut deferred = None;
                let mut navigation_requests = 0;
                for msg in requests {
                    let method = msg["method"].as_str().unwrap_or_default();
                    let range = json!({"start": {"line": 2, "character": 2},
                    "end": {"line": 2, "character": 7}});
                    let full_range = json!({"start": {"line": 0, "character": 0},
                    "end": {"line": 3, "character": 0}});
                    let expression = json!({"tag": [{"info": {"p": "shared-expression"}},
                    {"text": "True"}]});
                    if method == "textDocument/didOpen" {
                        framing::write_message(
                            &mut output,
                            &json!({"jsonrpc": "2.0",
                            "method": "textDocument/publishDiagnostics", "params": {
                                "uri": "file:///tmp/Navigation.lean", "version": 1,
                                "diagnostics": [{"range": range, "fullRange": full_range,
                                    "severity": 1, "message": "plain diagnostic"}]
                            }}),
                        )
                        .unwrap();
                    }
                    if method == "$/lean/test/progress" {
                        let line = &msg["params"]["line"];
                        framing::write_message(&mut output, &json!({"jsonrpc": "2.0",
                        "method": "$/lean/fileProgress", "params": {
                            "textDocument": {"uri": "file:///tmp/Navigation.lean", "version": 1},
                            "processing": [{"range": {"start": {"line": line, "character": 0},
                                "end": {"line": line, "character": 1}}}]
                        }})).unwrap();
                    }
                    if method == "$/lean/rpc/release" {
                        framing::write_message(
                            &mut output,
                            &json!({"jsonrpc": "2.0",
                        "method": "$/lean/test/released", "params": msg["params"]}),
                        )
                        .unwrap();
                    }
                    if method == "$/lean/test/completeLate" {
                        framing::write_message(
                            &mut output,
                            &json!({"jsonrpc": "2.0",
                        "id": deferred.take().expect("pending navigation request"),
                        "result": [{"targetUri": "file:///tmp/OldDefinition.lean",
                            "targetRange": {"start": {"line": 0, "character": 0},
                                "end": {"line": 0, "character": 1}},
                            "targetSelectionRange": {"start": {"line": 0, "character": 0},
                                "end": {"line": 0, "character": 1}},
                            "lease": {"p": "late-navigation-reference"}}]}),
                        )
                        .unwrap();
                    }
                    let Some(id) = msg.get("id").cloned() else {
                        continue;
                    };
                    let response = match method {
                        "initialize" => json!({"jsonrpc": "2.0", "id": id,
                        "result": {"capabilities": {}}}),
                        "$/lean/rpc/connect" => json!({"jsonrpc": "2.0", "id": id,
                        "result": {"sessionId": "navigation-session"}}),
                        "$/lean/rpc/call" => {
                            assert_eq!(msg["params"]["sessionId"], "navigation-session");
                            let result = match msg["params"]["method"].as_str().unwrap() {
                                "Lean.Widget.getInteractiveGoals" => json!({"goals": [{
                                    "hyps": [{"names": ["h"], "type": expression}],
                                    "type": {"append": [expression, {"text": " → "}, expression]},
                                    "mvarId": "navigation-goal"
                                }]}),
                                "Lean.Widget.getInteractiveTermGoal" => Value::Null,
                                "Lean.Widget.getInteractiveDiagnostics" => json!([{
                                    "range": range, "fullRange": full_range, "severity": 1,
                                    "message": {"append": [{"text": "rich diagnostic: "},
                                        {"tag": [{"expr": expression}, {"text": ""}]}]}
                                }]),
                                "Lean.Widget.getGoToLocation" => {
                                    let params = &msg["params"]["params"];
                                    assert_eq!(params["kind"], "definition");
                                    assert_eq!(params["info"], json!({"p": "shared-expression"}));
                                    queries.send(params["info"].clone()).unwrap();
                                    navigation_requests += 1;
                                    match definition_reply {
                                        DefinitionReply::DeferredFirst
                                            if navigation_requests == 1 =>
                                        {
                                            deferred = Some(id);
                                            continue;
                                        }
                                        DefinitionReply::Location
                                        | DefinitionReply::DeferredFirst => json!([{
                                            "targetUri": "file:///tmp/Definitions.lean",
                                            "targetRange": {"start": {"line": 0, "character": 0},
                                                "end": {"line": 9, "character": 0}},
                                            "targetSelectionRange": {
                                                "start": {"line": 7, "character": 3},
                                                "end": {"line": 7, "character": 7}}
                                        }]),
                                        DefinitionReply::Empty => json!([]),
                                        DefinitionReply::Unsupported => {
                                            framing::write_message(&mut output, &json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "error": {"code": -32601, "message": "not supported"}
                                        })).unwrap();
                                            continue;
                                        }
                                    }
                                }
                                method => panic!("unexpected structured request: {method}"),
                            };
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        }
                        _ => json!({"jsonrpc": "2.0", "id": id, "result": null}),
                    };
                    framing::write_message(&mut output, &response).unwrap();
                }
            });
        });
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"window": {"showDocument": {"support": false}}}
        }}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": "file:///tmp/Navigation.lean", "languageId": "lean4",
                "version": 1, "text": "example : True := by\n  😀 exact trivial\n  sorry\n"}
        }}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentHighlight",
            "params": {"textDocument": {"uri": "file:///tmp/Navigation.lean"},
                "position": {"line": 1, "character": 5}}}),
    ]);
    (proxy, dir, navigation_queries)
}

#[test]
fn markdown_navigation_links_sources_and_definitions_without_a_native_frontend() {
    let (mut proxy, dir, queries) =
        markdown_navigation_proxy("markdown-navigation", DefinitionReply::Location);
    let goals_file = dir.join(".lake/InfoView.md");
    let text = wait_for_file(&goals_file, |text| {
        text.contains("Definitions:") && text.contains("rich diagnostic")
    });
    assert!(text.contains("h : True\n⊢ True → True"), "{text}");
    assert!(text.contains("Navigation.lean:2:6]("), "{text}");
    // Lean's UTF-16 column 5 follows a supplementary character: Zed's
    // scalar-counted column is 5, rather than the unconverted 6.
    assert!(text.contains("Navigation.lean#L2C5)"), "{text}");
    assert!(text.contains("[3:3]("), "{text}");
    assert!(text.contains("Navigation.lean#L3C3)"), "{text}");
    assert!(text.contains("## Messages\n"), "{text}");
    assert!(text.contains("## All messages (1)"), "{text}");
    assert!(!text.contains("plain diagnostic"), "{text}");
    assert!(text.contains("Definitions: [True]("), "{text}");
    // The definition file is unopened: preserve its exact selection line,
    // without inventing a column or using the enclosing targetRange.
    assert!(text.contains("Definitions.lean#L8)"), "{text}");
    assert!(!text.contains("Definitions.lean#L1)"), "{text}");
    let mut in_code = false;
    let mut definition_blocks = 0;
    for line in text.lines() {
        if line.starts_with("```") {
            in_code = !in_code;
        }
        if line.starts_with("Definitions:") {
            assert!(!in_code, "definition links must be clickable: {text}");
            definition_blocks += 1;
        }
    }
    assert_eq!(
        definition_blocks, 3,
        "goal and both message sections: {text}"
    );
    assert_eq!(
        queries.recv_timeout(TIMEOUT).unwrap(),
        json!({"p": "shared-expression"})
    );

    // A status-only redraw reuses a lookup shared by the goal, hypothesis,
    // repeated expression tags and the two presentations of the rich message.
    for line in [0, 1] {
        proxy.send([json!({"jsonrpc": "2.0", "method": "$/lean/test/progress",
            "params": {"line": line}})]);
        let updated = wait_for_file(&goals_file, |text| {
            text.contains(&format!("elaborating line {}", line + 1))
                && text.contains("Definitions:")
        });
        assert!(
            updated.contains(&format!("elaborating line {}", line + 1)),
            "{updated}"
        );
        assert!(updated.contains("Definitions.lean#L8)"), "{updated}");
    }
    assert!(
        queries.recv_timeout(Duration::from_millis(400)).is_err(),
        "duplicate references and progress must not repeat definition RPCs"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_markdown_navigation_preserves_goals_and_caches_negative_results() {
    for (name, reply) in [
        ("markdown-navigation-empty", DefinitionReply::Empty),
        (
            "markdown-navigation-unsupported",
            DefinitionReply::Unsupported,
        ),
    ] {
        let (mut proxy, dir, queries) = markdown_navigation_proxy(name, reply);
        let goals_file = dir.join(".lake/InfoView.md");
        assert_eq!(
            queries.recv_timeout(TIMEOUT).unwrap(),
            json!({"p": "shared-expression"})
        );
        // The progress message follows the navigation reply on the server pipe,
        // making its rendered status a barrier for the optional RPC response.
        proxy.send([json!({"jsonrpc": "2.0", "method": "$/lean/test/progress",
            "params": {"line": 1}})]);
        let text = wait_for_file(&goals_file, |text| {
            text.contains("elaborating line 2") && text.contains("rich diagnostic")
        });
        assert!(text.contains("h : True\n⊢ True → True"), "{text}");
        assert!(text.contains("elaborating line 2"), "{text}");
        assert!(text.contains("Navigation.lean#L3C3)"), "{text}");
        assert!(!text.contains("Definitions:"), "{text}");
        assert!(!text.contains("InfoView request failed"), "{text}");
        assert!(
            queries.recv_timeout(Duration::from_millis(400)).is_err(),
            "empty and unsupported lookups must not be retried on a redraw"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn markdown_navigation_discards_old_version_links_and_releases_late_references() {
    let (mut proxy, dir, queries) =
        markdown_navigation_proxy("markdown-navigation-late", DefinitionReply::DeferredFirst);
    let goals_file = dir.join(".lake/InfoView.md");
    queries.recv_timeout(TIMEOUT).expect("first version lookup");
    proxy.send([
        json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
            "textDocument": {"uri": "file:///tmp/Navigation.lean", "version": 2},
            "contentChanges": [{"text": "example : True := by\n  exact trivial\n"}]
        }}),
    ]);
    queries
        .recv_timeout(TIMEOUT)
        .expect("replacement version lookup");
    let text = wait_for_file(&goals_file, |text| {
        text.contains("Definitions.lean#L8)") && text.contains("Navigation.lean#L2C6)")
    });
    assert!(text.contains("Definitions.lean#L8)"), "{text}");
    assert!(text.contains("Navigation.lean#L2C6)"), "{text}");
    assert!(!text.contains("rich diagnostic"), "{text}");

    proxy.send([json!({"jsonrpc": "2.0", "method": "$/lean/test/completeLate"})]);
    let received = proxy.receive_until(|messages| {
        messages.iter().any(|message| {
            message["method"] == "$/lean/test/released"
                && message["params"]["refs"].as_array().is_some_and(|refs| {
                    refs.iter()
                        .any(|reference| reference["p"] == "late-navigation-reference")
                })
        })
    });
    assert!(
        received.iter().any(|message| {
            message["method"] == "$/lean/test/released"
                && message["params"]["refs"].as_array().is_some_and(|refs| {
                    refs.iter()
                        .any(|reference| reference["p"] == "late-navigation-reference")
                })
        }),
        "late navigation references must be released: {received:?}"
    );
    let after_late = std::fs::read_to_string(&goals_file).unwrap();
    assert!(
        after_late.contains("h : True\n⊢ True → True"),
        "{after_late}"
    );
    assert!(after_late.contains("Definitions.lean#L8)"), "{after_late}");
    assert!(!after_late.contains("OldDefinition.lean"), "{after_late}");
    assert!(queries.recv_timeout(Duration::from_millis(400)).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disabling_infoview_keeps_unicode_input_hovers_status_and_reference_available() {
    const SHOW_ABBREVIATIONS: &str = "Lean 4: Show Unicode Input Abbreviations";
    const OPEN_INFOVIEW: &str = "Lean 4: Open InfoView";
    let dir = temp_dir("infoview-disabled");
    let goals_file = dir.join(".lake/InfoView.md");
    let mut config = Config::new(goals_file.clone());
    config.infoview = false;
    // Leave auto-open and goal hover at their defaults: neither may override the switch.
    let (client_in, input) = pipe().unwrap();
    let (client_out, output) = pipe().unwrap();
    let (server_requests, server_in) = pipe().unwrap();
    let (server_output, server_out) = pipe().unwrap();
    let requests = messages(server_requests);
    thread::spawn(move || run(config, client_in, output, server_in, server_output));
    let mut proxy = Proxy {
        input,
        output: messages(client_out),
    };
    let mut server_out = server_out;
    let uri = "file:///tmp/WithoutView.lean";
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {
                "window": {"showDocument": {"support": true}},
                "workspace": {"applyEdit": true, "workspaceEdit": {"documentChanges": true}}
            }
        }}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
            "uri": uri, "languageId": "lean4", "version": 1, "text": "theorem checked : True := by trivial\nℝ \\alp"
        }}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentHighlight", "params": {
            "textDocument": {"uri": uri}, "position": {"line": 0, "character": 5}
        }}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "textDocument/hover", "params": {
            "textDocument": {"uri": uri}, "position": {"line": 1, "character": 0}
        }}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "textDocument/completion", "params": {
            "textDocument": {"uri": uri}, "position": {"line": 1, "character": 6}
        }}),
        execute_command(json!(5), OPEN_INFOVIEW),
    ]);
    // Reply only to the external hover and initialization, then use a normal
    // request as a processing barrier. No worker goal request may be emitted.
    let mut forwarded = Vec::new();
    loop {
        let request = requests.recv_timeout(TIMEOUT).unwrap();
        let method = request["method"].as_str().unwrap();
        forwarded.push(method.to_owned());
        if method == "initialize" {
            framing::write_message(&mut server_out, &json!({"jsonrpc": "2.0", "id": 1,
                "result": {"capabilities": {"executeCommandProvider": {"commands": ["lean.original"]}}}
            })).unwrap();
        } else if method == "textDocument/hover" {
            framing::write_message(
                &mut server_out,
                &json!({"jsonrpc": "2.0", "id": 3,
                    "result": {"contents": {"kind": "markdown", "value": "Native hover"}}
                }),
            )
            .unwrap();
            break;
        }
    }
    let diagnostics = json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
        "uri": uri, "version": 1, "diagnostics": [{
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
            "severity": 3, "isSilent": true, "leanTags": [2], "message": "Goals accomplished!"
        }]
    }});
    framing::write_message(&mut server_out, &diagnostics).unwrap();
    framing::write_message(
        &mut server_out,
        &json!({"jsonrpc": "2.0", "method": "$/lean/fileProgress",
            "params": {"textDocument": {"uri": uri}, "processing": []}
        }),
    )
    .unwrap();
    let received = proxy.receive_until(|messages| {
        [1, 3, 4, 5]
            .iter()
            .all(|id| messages.iter().any(|msg| msg["id"] == *id))
            && messages
                .iter()
                .any(|msg| msg["method"] == "$/lean/fileProgress")
    });
    let by_id = |id| received.iter().find(|msg| msg["id"] == id).unwrap();
    assert_eq!(
        by_id(1)["result"]["capabilities"]["executeCommandProvider"]["commands"],
        json!(["lean.original", SHOW_ABBREVIATIONS])
    );
    let hover = by_id(3)["result"]["contents"]["value"].as_str().unwrap();
    assert!(
        hover.contains("Native hover") && hover.contains("Unicode input"),
        "{hover}"
    );
    assert!(!hover.contains('⊢'));
    assert_eq!(by_id(4)["result"]["items"][0]["textEdit"]["newText"], "α");
    assert!(
        by_id(5)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("infoview.enabled")
    );
    let diagnostic = received
        .iter()
        .find(|msg| msg["method"] == "textDocument/publishDiagnostics")
        .unwrap();
    assert_eq!(
        diagnostic["params"]["diagnostics"][0]["message"],
        "✅ Goals accomplished"
    );
    assert!(
        !received
            .iter()
            .any(|msg| msg["method"] == "window/showDocument")
    );
    assert!(!goals_file.exists());

    proxy.send([
        json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 2}, "contentChanges": [{
                "range": {"start": {"line": 1, "character": 6}, "end": {"line": 1, "character": 6}},
                "text": " "
            }]
        }}),
    ]);
    let edits = proxy.receive_until(|messages| {
        messages
            .iter()
            .any(|msg| msg["method"] == "workspace/applyEdit")
    });
    let edit = edits
        .iter()
        .find(|msg| msg["method"] == "workspace/applyEdit")
        .unwrap();
    assert_eq!(
        edit["params"]["edit"]["documentChanges"][0]["edits"][0]["newText"],
        "α"
    );

    // The reference command is independent of both goal queries and the view file.
    proxy.send([execute_command(json!(6), SHOW_ABBREVIATIONS)]);
    let reference = proxy.receive_until(|messages| {
        messages
            .iter()
            .any(|msg| msg["method"] == "window/showDocument")
    });
    let open = reference
        .iter()
        .find(|msg| msg["method"] == "window/showDocument")
        .unwrap();
    assert!(
        open["params"]["uri"]
            .as_str()
            .unwrap()
            .ends_with("/AbbreviationView.md")
    );
    proxy.send([
        json!({"jsonrpc": "2.0", "id": open["id"], "result": {"success": true}}),
        execute_command(json!(7), "lean.original"),
    ]);
    assert!(
        proxy
            .receive_until(|messages| messages.iter().any(|msg| msg["id"] == 6))
            .iter()
            .any(|msg| msg["id"] == 6 && msg.get("result").is_some())
    );
    loop {
        let request = requests.recv_timeout(TIMEOUT).unwrap();
        let method = request["method"].as_str().unwrap();
        forwarded.push(method.to_owned());
        if request["id"] == 7 {
            break;
        }
    }
    assert!(
        !forwarded
            .iter()
            .any(|method| method.starts_with("$/lean/plain")),
        "{forwarded:?}"
    );
    assert!(requests.recv_timeout(Duration::from_millis(250)).is_err());
    assert!(!goals_file.exists());
    assert!(!goals_file.with_extension("opened").exists());
    assert!(dir.join(".lake/AbbreviationView.md").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unicode_hover_hints_preserve_native_content_and_respect_feature_switches() {
    for (index, (abbreviations, goals)) in
        [(true, true), (true, false), (false, true), (false, false)]
            .into_iter()
            .enumerate()
    {
        let dir = temp_dir(&format!("unicode-hover-{index}"));
        let mut config = Config::new(dir.join("InfoView.md"));
        config.auto_open = false;
        config.abbreviations = abbreviations;
        config.hover = goals;
        let mut proxy = Proxy::start(config);
        let uri = "file:///tmp/Hover.lean";
        let hover = |id, line, character| {
            json!({"jsonrpc": "2.0", "id": id, "method": "textDocument/hover", "params": {
                "textDocument": {"uri": uri}, "position": {"line": line, "character": character}
            }})
        };
        proxy.send([
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "capabilities": {"workspace": {"applyEdit": true}}
            }}),
            json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
                "uri": uri, "languageId": "lean4", "version": 1, "text": "variable (x : ℝ)\n→ₗ\nNat"
            }}}),
            hover(2, 0, 14),
            hover(3, 1, 0),
            hover(4, 1, 1),
            hover(5, 2, 0),
        ]);
        let received = proxy.receive_until(|r| (2..=5).all(|id| r.iter().any(|m| m["id"] == id)));
        let result = |id: i64| &received.iter().find(|m| m["id"] == id).unwrap()["result"];
        let real = result(2)["contents"]["value"].as_str().unwrap();
        assert!(real.starts_with("HOVER"));
        assert_eq!(real.contains("Unicode input"), abbreviations);
        assert_eq!(real.contains("Tactic state"), goals);
        if abbreviations {
            assert!(real.contains("\\R"));
            assert!(real.contains("\\Real"));
        }
        for id in [3, 4] {
            if abbreviations {
                let symbol = result(id);
                let text = symbol["contents"]["value"].as_str().unwrap();
                assert!(text.contains("→ₗ"));
                assert!(text.contains("\\linearmap"));
                assert_eq!(text.contains("Tactic state"), goals);
                assert_eq!(
                    symbol["range"],
                    json!({"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}})
                );
            } else {
                assert!(result(id).is_null(), "native empty hover remains empty");
            }
        }
        let ordinary = result(5)["contents"]["value"].as_str().unwrap();
        assert!(ordinary.starts_with("HOVER"));
        assert!(!ordinary.contains("Unicode input"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

const SHOW_ABBREVIATIONS: &str = "Lean 4: Show Unicode Input Abbreviations";
const OPEN_INFOVIEW: &str = "Lean 4: Open InfoView";

fn execute_command(id: Value, command: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "workspace/executeCommand", "params": {"command": command}})
}

#[test]
fn opens_infoview_on_command_without_auto_open_and_preserves_existing_goals() {
    for (index, filename) in [".lake/InfoView.md", "custom/MyGoals.md"]
        .into_iter()
        .enumerate()
    {
        let dir = temp_dir(&format!("infoview-command-{index}"));
        let goals_file = dir.join(filename);
        let mut config = Config::new(goals_file.clone());
        config.auto_open = false;
        config.abbreviations = false;
        let mut proxy = Proxy::start(config);
        proxy.send([
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "capabilities": {"window": {"showDocument": {"support": true}}}
            }}),
        ]);
        let initialized = proxy.receive_until(|r| r.iter().any(|m| m["id"] == 1));
        let capabilities =
            &initialized.iter().find(|m| m["id"] == 1).unwrap()["result"]["capabilities"];
        assert_eq!(
            capabilities["executeCommandProvider"]["commands"],
            json!(["lean.original", SHOW_ABBREVIATIONS, OPEN_INFOVIEW])
        );
        assert!(
            !initialized
                .iter()
                .any(|m| m["method"] == "window/showDocument")
        );
        let goals = "## Goal\n\n```lean\nx : Nat\n⊢ x = x\n```\n";
        std::fs::write(&goals_file, goals).unwrap();

        for id in ["open-infoview", "reopen-infoview"] {
            proxy.send([execute_command(json!(id), OPEN_INFOVIEW)]);
            let requested =
                proxy.receive_until(|r| r.iter().any(|m| m["method"] == "window/showDocument"));
            let open = requested
                .iter()
                .find(|m| m["method"] == "window/showDocument")
                .unwrap();
            assert_eq!(open["params"]["takeFocus"], true);
            assert_eq!(open["params"]["external"], false);
            assert!(open["params"]["uri"].as_str().unwrap().ends_with(filename));
            assert_eq!(std::fs::read_to_string(&goals_file).unwrap(), goals);
            assert!(!requested.iter().any(|m| m["id"] == id));
            proxy.send([json!({"jsonrpc": "2.0", "id": open["id"], "result": {"success": true}})]);
            let completed = proxy.receive_until(|r| r.iter().any(|m| m["id"] == id));
            assert_eq!(
                completed.iter().find(|m| m["id"] == id).unwrap(),
                &json!({"jsonrpc": "2.0", "id": id, "result": null})
            );
            assert!(goals_file.with_extension("opened").exists());
        }
        assert!(!goals_file.with_file_name("AbbreviationView.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn infoview_command_recreates_missing_files_and_reports_write_failures() {
    let dir = temp_dir("infoview-command-missing");
    let goals_file = dir.join(".lake/InfoView.md");
    let mut config = Config::new(goals_file.clone());
    config.auto_open = false;
    let mut proxy = Proxy::start(config);
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"window": {"showDocument": {"support": true}}}
        }}),
    ]);
    assert!(
        proxy
            .receive_until(|r| r.iter().any(|m| m["id"] == 1))
            .iter()
            .any(|m| m["id"] == 1)
    );
    std::fs::remove_file(&goals_file).unwrap();
    proxy.send([execute_command(json!(2), OPEN_INFOVIEW)]);
    let requested = proxy.receive_until(|r| r.iter().any(|m| m["method"] == "window/showDocument"));
    let open = requested
        .iter()
        .find(|m| m["method"] == "window/showDocument")
        .unwrap();
    assert!(
        std::fs::read_to_string(&goals_file)
            .unwrap()
            .contains("Move the cursor inside a Lean file")
    );
    proxy.send([json!({"jsonrpc": "2.0", "id": open["id"], "result": {"success": true}})]);
    assert!(
        proxy
            .receive_until(|r| r.iter().any(|m| m["id"] == 2))
            .iter()
            .any(|m| m["id"] == 2)
    );

    std::fs::remove_file(&goals_file).unwrap();
    std::fs::create_dir(&goals_file).unwrap();
    proxy.send([execute_command(json!(3), OPEN_INFOVIEW)]);
    let received = proxy.receive_until(|r| r.iter().any(|m| m["id"] == 3));
    let response = received.iter().find(|m| m["id"] == 3).unwrap();
    assert_eq!(response["error"]["code"], -32803);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Cannot write")
    );
    assert!(
        !received
            .iter()
            .any(|m| m["method"] == "window/showDocument")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opens_the_complete_reference_on_demand_and_preserves_lean_commands() {
    for abbreviations in [true, false] {
        let dir = temp_dir(&format!("reference-{abbreviations}"));
        let reference = dir.join(".lake/AbbreviationView.md");
        let mut config = Config::new(dir.join(".lake/InfoView.md"));
        config.auto_open = false;
        config.abbreviations = abbreviations;
        let mut proxy = Proxy::start(config);
        // Browsing does not need workspace/applyEdit or automatic Unicode input.
        proxy.send([
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "capabilities": {"window": {"showDocument": {"support": true}}}
            }}),
        ]);
        let initialized = proxy.receive_until(|r| r.iter().any(|m| m["id"] == 1));
        let capabilities =
            &initialized.iter().find(|m| m["id"] == 1).unwrap()["result"]["capabilities"];
        assert_eq!(
            capabilities["executeCommandProvider"],
            json!({
                "commands": ["lean.original", SHOW_ABBREVIATIONS, OPEN_INFOVIEW], "workDoneProgress": true,
            })
        );
        assert_eq!(
            capabilities["completionProvider"]["triggerCharacters"],
            json!(["."])
        );
        assert!(
            !reference.exists(),
            "do not create the reference at startup"
        );

        let command_id = json!("browse-unicode");
        proxy.send([execute_command(command_id.clone(), SHOW_ABBREVIATIONS)]);
        let requested =
            proxy.receive_until(|r| r.iter().any(|m| m["method"] == "window/showDocument"));
        let open = requested
            .iter()
            .find(|m| m["method"] == "window/showDocument")
            .unwrap();
        assert_eq!(open["params"]["takeFocus"], true);
        assert_eq!(open["params"]["external"], false);
        assert!(
            open["params"]["uri"]
                .as_str()
                .unwrap()
                .ends_with("/.lake/AbbreviationView.md")
        );
        assert!(
            !requested.iter().any(|m| m["id"] == command_id),
            "wait for the open result"
        );
        let text = std::fs::read_to_string(&reference).unwrap();
        assert!(text.starts_with("| Abbreviation | Unicode symbol |\n| --- | --- |\n"));
        assert!(text.contains("` \\R `, ` \\br `, ` \\bbR `, ` \\Real `, ` \\real `"));
        assert!(text.contains(" | ` ⟨$CURSOR⟩ ` |"));
        assert!(text.contains(" | ` →ₗ ` |"));
        proxy.send([
            json!({"jsonrpc": "2.0", "id": open["id"], "result": {"success": true}}),
            execute_command(json!(2), "lean.original"),
        ]);
        let completed = proxy.receive_until(|r| {
            r.iter().any(|m| m["id"] == command_id) && r.iter().any(|m| m["id"] == 2)
        });
        assert_eq!(
            completed.iter().find(|m| m["id"] == command_id).unwrap(),
            &json!({"jsonrpc": "2.0", "id": command_id, "result": null})
        );
        assert_eq!(
            completed.iter().find(|m| m["id"] == 2).unwrap()["result"],
            json!({"from": "Lean", "params": {"command": "lean.original"}})
        );

        // Reopening unchanged data must not trigger another file rewrite.
        let old_time = std::time::UNIX_EPOCH + Duration::from_secs(946_684_800);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&reference)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        proxy.send([execute_command(json!(3), SHOW_ABBREVIATIONS)]);
        let reopened =
            proxy.receive_until(|r| r.iter().any(|m| m["method"] == "window/showDocument"));
        let open = reopened
            .iter()
            .find(|m| m["method"] == "window/showDocument")
            .unwrap();
        assert_eq!(
            std::fs::metadata(&reference).unwrap().modified().unwrap(),
            old_time
        );
        proxy.send([json!({"jsonrpc": "2.0", "id": open["id"], "result": {"success": true}})]);
        assert!(
            proxy
                .receive_until(|r| r.iter().any(|m| m["id"] == 3))
                .iter()
                .any(|m| m["id"] == 3)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn view_commands_are_not_advertised_without_show_document_support() {
    let dir = temp_dir("reference-unsupported");
    let mut config = Config::new(dir.join("InfoView.md"));
    config.auto_open = false;
    let mut proxy = Proxy::start(config);
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"workspace": {"applyEdit": true}}
        }}),
        execute_command(json!(2), SHOW_ABBREVIATIONS),
        execute_command(json!(3), OPEN_INFOVIEW),
    ]);
    let received = proxy.receive_until(|r| (1..=3).all(|id| r.iter().any(|m| m["id"] == id)));
    assert_eq!(
        received.iter().find(|m| m["id"] == 1).unwrap()["result"]["capabilities"]["executeCommandProvider"],
        json!({"commands": ["lean.original"], "workDoneProgress": true})
    );
    for id in [2, 3] {
        assert!(
            received.iter().find(|m| m["id"] == id).unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("window/showDocument")
        );
    }
    assert!(
        !received
            .iter()
            .any(|m| m["method"] == "window/showDocument")
    );
    assert!(!dir.join("AbbreviationView.md").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn view_commands_report_open_failures_and_protocol_errors() {
    let dir = temp_dir("reference-open-failure");
    let mut config = Config::new(dir.join("InfoView.md"));
    config.auto_open = false;
    let mut proxy = Proxy::start(config);
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"window": {"showDocument": {"support": true}}}
        }}),
    ]);
    for (index, (command, reply)) in [
        (SHOW_ABBREVIATIONS, json!({"result": {"success": false}})),
        (
            SHOW_ABBREVIATIONS,
            json!({"error": {"code": -32603, "message": "file could not be opened"}}),
        ),
        (OPEN_INFOVIEW, json!({"result": {"success": false}})),
        (
            OPEN_INFOVIEW,
            json!({"error": {"code": -32603, "message": "file could not be opened"}}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = json!(index + 2);
        proxy.send([execute_command(id.clone(), command)]);
        let received =
            proxy.receive_until(|r| r.iter().any(|m| m["method"] == "window/showDocument"));
        let open = received
            .iter()
            .find(|m| m["method"] == "window/showDocument")
            .unwrap();
        let mut reply = reply;
        reply["jsonrpc"] = json!("2.0");
        reply["id"] = open["id"].clone();
        proxy.send([reply]);
        let completed = proxy.receive_until(|r| r.iter().any(|m| m["id"] == id));
        let response = completed.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(response["error"]["code"], -32803);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Cannot open")
        );
    }
    assert!(!dir.join("InfoView.opened").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reference_command_reports_write_failures_and_does_not_overwrite_the_infoview() {
    for collision in [true, false] {
        let dir = temp_dir(&format!("reference-write-failure-{collision}"));
        let path = dir.join("AbbreviationView.md");
        let goals = if collision {
            path.clone()
        } else {
            dir.join("InfoView.md")
        };
        let mut config = Config::new(goals.clone());
        config.auto_open = false;
        let mut proxy = Proxy::start(config);
        proxy.send([
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "capabilities": {"window": {"showDocument": {"support": true}}}
            }}),
        ]);
        assert!(
            proxy
                .receive_until(|r| r.iter().any(|m| m["id"] == 1))
                .iter()
                .any(|m| m["id"] == 1)
        );
        let infoview = std::fs::read(&goals).unwrap();
        if !collision {
            std::fs::create_dir(&path).unwrap();
        }
        proxy.send([execute_command(json!(2), SHOW_ABBREVIATIONS)]);
        let received = proxy.receive_until(|r| r.iter().any(|m| m["id"] == 2));
        let response = received.iter().find(|m| m["id"] == 2).unwrap();
        assert_eq!(response["error"]["code"], -32803);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Cannot write")
        );
        assert!(
            !received
                .iter()
                .any(|m| m["method"] == "window/showDocument")
        );
        assert_eq!(std::fs::read(&goals).unwrap(), infoview);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn expands_abbreviation_with_apply_edit() {
    let dir = temp_dir("abbrev");
    let mut config = Config::new(dir.join("InfoView.md"));
    config.auto_open = false;
    let mut proxy = Proxy::start(config);

    let uri = "file:///tmp/B.lean";
    let typed = |version: i64, character: u64, text: &str| {
        json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": version},
            "contentChanges": [{"range": {"start": {"line": 0, "character": character},
                                          "end": {"line": 0, "character": character}}, "text": text}]
        }})
    };
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {
            "workspace": {"applyEdit": true, "workspaceEdit": {"documentChanges": true}}}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen",
               "params": {"textDocument": {"uri": uri, "languageId": "lean4", "version": 1, "text": "x : \n"}}}),
        typed(2, 4, "\\"),
        typed(3, 5, "R"),
        typed(4, 6, " "),
    ]);

    let is_edit = |m: &Value| m["method"] == "workspace/applyEdit";
    let received = proxy.receive_until(|r| r.iter().any(is_edit));
    let edit = received
        .iter()
        .find(|m| is_edit(m))
        .expect("applyEdit request");
    let change = &edit["params"]["edit"]["documentChanges"][0];
    assert_eq!(change["textDocument"]["version"], 4);
    assert_eq!(change["edits"][0]["newText"], "ℝ");
    assert_eq!(change["edits"][0]["range"]["start"]["character"], 4);
    assert_eq!(change["edits"][0]["range"]["end"]["character"], 6);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn finishes_partial_abbreviations_with_a_versioned_edit() {
    let dir = temp_dir("abbrev-prefix");
    let mut config = Config::new(dir.join("InfoView.md"));
    config.auto_open = false;
    let mut proxy = Proxy::start(config);
    let uri = "file:///tmp/Prefix.lean";
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {
            "workspace": {"applyEdit": true, "workspaceEdit": {"documentChanges": true}}}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
            "uri": uri, "languageId": "lean4", "version": 1, "text": "x : \\alp"}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 2}, "contentChanges": [{
                "range": {"start": {"line": 0, "character": 8}, "end": {"line": 0, "character": 8}},
                "text": " "
            }]
        }}),
    ]);
    let received = proxy.receive_until(|r| r.iter().any(|m| m["method"] == "workspace/applyEdit"));
    let edit = received
        .iter()
        .find(|m| m["method"] == "workspace/applyEdit")
        .unwrap();
    let change = &edit["params"]["edit"]["documentChanges"][0];
    assert_eq!(change["textDocument"]["version"], 2);
    assert_eq!(
        change["edits"][0],
        json!({
            "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 8}},
            "newText": "α"
        })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn offers_unicode_completions_and_keeps_lean_completions_working() {
    let dir = temp_dir("abbrev-completion");
    let mut config = Config::new(dir.join("InfoView.md"));
    config.auto_open = false;
    let mut proxy = Proxy::start(config);
    let uri = "file:///tmp/Completion.lean";
    let complete = |id: i64, line: u64, character: u64| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "textDocument/completion", "params": {
                "textDocument": {"uri": uri}, "position": {"line": line, "character": character}
            }
        })
    };
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"workspace": {"applyEdit": true}}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
            "uri": uri, "languageId": "lean4", "version": 1, "text": "def x := \\alp\n\\R"}}}),
        complete(2, 0, 13),
        complete(3, 1, 2),
        complete(4, 0, 3),
    ]);
    let received = proxy.receive_until(|r| (1..=4).all(|id| r.iter().any(|m| m["id"] == id)));
    let by_id = |id: i64| received.iter().find(|m| m["id"] == id).unwrap();
    assert_eq!(
        by_id(1)["result"]["capabilities"]["completionProvider"],
        json!({
            "resolveProvider": true, "triggerCharacters": [".", "\\"]
        })
    );
    let item = &by_id(2)["result"]["items"][0];
    assert_eq!(item["label"], "\\alpha");
    assert_eq!(
        item["textEdit"],
        json!({
            "range": {"start": {"line": 0, "character": 9}, "end": {"line": 0, "character": 13}},
            "newText": "α"
        })
    );
    assert_eq!(by_id(3)["result"]["items"][0]["textEdit"]["newText"], "ℝ");
    assert_eq!(
        by_id(4)["result"],
        json!([{"label": "nativeLeanCompletion"}])
    );

    proxy.send([
        json!({"jsonrpc": "2.0", "id": 5, "method": "completionItem/resolve", "params": item}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "completionItem/resolve", "params": {
            "label": "nativeLeanCompletion", "data": {"native": true}
        }}),
    ]);
    let resolved = proxy.receive_until(|r| (5..=6).all(|id| r.iter().any(|m| m["id"] == id)));
    assert_eq!(
        resolved.iter().find(|m| m["id"] == 5).unwrap()["result"],
        *item
    );
    assert_eq!(
        resolved.iter().find(|m| m["id"] == 6).unwrap()["result"]["detail"],
        "resolved by Lean"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disabled_abbreviations_leave_completion_capabilities_and_requests_unchanged() {
    let dir = temp_dir("abbrev-disabled");
    let mut config = Config::new(dir.join("InfoView.md"));
    config.auto_open = false;
    config.abbreviations = false;
    let mut proxy = Proxy::start(config);
    let uri = "file:///tmp/Disabled.lean";
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"workspace": {"applyEdit": true}}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
            "uri": uri, "languageId": "lean4", "version": 1, "text": "\\alp"}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/completion", "params": {
            "textDocument": {"uri": uri}, "position": {"line": 0, "character": 4}
        }}),
    ]);
    let received = proxy.receive_until(|r| (1..=2).all(|id| r.iter().any(|m| m["id"] == id)));
    assert_eq!(
        received.iter().find(|m| m["id"] == 1).unwrap()["result"]["capabilities"]["completionProvider"],
        json!({
            "resolveProvider": true, "triggerCharacters": ["."]
        })
    );
    assert_eq!(
        received.iter().find(|m| m["id"] == 2).unwrap()["result"],
        json!([{"label": "nativeLeanCompletion"}])
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn paired_abbreviations_use_versioned_snippets_when_typed_or_terminated() {
    let dir = temp_dir("paired-edits");
    let mut config = Config::new(dir.join("InfoView.md"));
    config.auto_open = false;
    let mut proxy = Proxy::start(config);
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "capabilities": {"workspace": {"applyEdit": true, "workspaceEdit": {
                "documentChanges": true, "snippetEditSupport": true
            }}}
        }}),
    ]);

    for (index, (abbr, snippet)) in [
        ("<>", "⟨${0}⟩"),
        ("[[]]", "⟦${0}⟧"),
        ("f<<>>", "«${0}»"),
        ("norm", "‖${0}‖"),
    ]
    .into_iter()
    .enumerate()
    {
        for terminated in [false, true] {
            let uri = format!("file:///tmp/Pair{index}-{terminated}.lean");
            let (before, typed) = if terminated {
                (abbr, " ")
            } else {
                abbr.split_at(abbr.len() - 1)
            };
            let text = format!("𝔸 \\{before}");
            let character = text.encode_utf16().count();
            proxy.send([
                json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
                    "uri": uri, "languageId": "lean4", "version": 1, "text": text
                }}}),
                json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
                    "textDocument": {"uri": uri, "version": 2}, "contentChanges": [{
                        "range": {"start": {"line": 0, "character": character},
                                  "end": {"line": 0, "character": character}}, "text": typed
                    }]
                }}),
            ]);
            let received =
                proxy.receive_until(|r| r.iter().any(|m| m["method"] == "workspace/applyEdit"));
            let request = received
                .iter()
                .find(|m| m["method"] == "workspace/applyEdit")
                .unwrap();
            let change = &request["params"]["edit"]["documentChanges"][0];
            assert_eq!(change["textDocument"], json!({"uri": uri, "version": 2}));
            assert_eq!(
                change["edits"][0],
                json!({
                    "range": {"start": {"line": 0, "character": 3},
                              "end": {"line": 0, "character": 4 + abbr.len()}},
                    "snippet": {"kind": "snippet", "value": snippet}
                }),
                "{abbr}, terminated={terminated}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workspace_and_completion_snippet_capabilities_are_independent() {
    for (index, (document_changes, workspace_snippets, completion_snippets)) in [
        (true, true, true),
        (true, false, true),
        (true, true, false),
        (true, false, false),
        (false, true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = temp_dir(&format!("paired-capabilities-{index}"));
        let mut config = Config::new(dir.join("InfoView.md"));
        config.auto_open = false;
        let mut proxy = Proxy::start(config);
        let uri = "file:///tmp/PartialPair.lean";
        proxy.send([
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {
                "workspace": {"applyEdit": true, "workspaceEdit": {
                    "documentChanges": document_changes, "snippetEditSupport": workspace_snippets
                }},
                "textDocument": {"completion": {"completionItem": {"snippetSupport": completion_snippets}}}
            }}}),
            json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
                "uri": uri, "languageId": "lean4", "version": 1, "text": "\\nor"
            }}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/completion", "params": {
                "textDocument": {"uri": uri}, "position": {"line": 0, "character": 4}
            }}),
            json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
                "textDocument": {"uri": uri, "version": 2}, "contentChanges": [{
                    "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 4}},
                    "text": " "
                }]
            }}),
        ]);
        let received = proxy.receive_until(|r| {
            r.iter().any(|m| m["id"] == 2) && r.iter().any(|m| m["method"] == "workspace/applyEdit")
        });
        let item = &received.iter().find(|m| m["id"] == 2).unwrap()["result"]["items"][0];
        assert_eq!(
            item["insertTextFormat"],
            if completion_snippets { 2 } else { 1 }
        );
        assert_eq!(
            item["textEdit"]["newText"],
            if completion_snippets {
                "‖${0}‖"
            } else {
                "‖‖"
            }
        );
        let request = received
            .iter()
            .find(|m| m["method"] == "workspace/applyEdit")
            .unwrap();
        let edit = if document_changes {
            &request["params"]["edit"]["documentChanges"][0]["edits"][0]
        } else {
            &request["params"]["edit"]["changes"][uri][0]
        };
        assert_eq!(
            edit["range"]["end"]["character"], 4,
            "the space is outside the replacement"
        );
        if document_changes && workspace_snippets {
            assert_eq!(
                edit["snippet"],
                json!({"kind": "snippet", "value": "‖${0}‖"})
            );
            assert!(edit.get("newText").is_none());
        } else {
            assert_eq!(edit["newText"], "‖‖");
            assert!(edit.get("snippet").is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn opens_infoview_once_per_project() {
    let dir = temp_dir("open-once");
    let goals_file = dir.join(".lake/InfoView.md");
    let open = |proxy: &mut Proxy| {
        proxy.send([
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"capabilities": {"window": {"showDocument": {"support": true}}}}}),
            json!({"jsonrpc": "2.0", "method": "textDocument/didOpen",
                   "params": {"textDocument": {"uri": "file:///tmp/C.lean", "languageId": "lean4",
                                               "version": 1, "text": ""}}}),
        ]);
        let is_show = |m: &Value| m["method"] == "window/showDocument";
        // showDocument, if sent, follows the initialize response within moments.
        let received = proxy.receive_until(|r| r.iter().any(|m| m["id"] == 1));
        let extra = proxy.output.recv_timeout(Duration::from_millis(300)).ok();
        received.iter().chain(&extra).any(is_show)
    };

    assert!(open(&mut Proxy::start(Config::new(goals_file.clone()))));
    let opened = dir.join(".lake/InfoView.opened");
    wait_for_file(&opened, |_| opened.exists());
    assert!(opened.exists());
    // Zed restores the open preview with the layout; do not open a second one.
    assert!(!open(&mut Proxy::start(Config::new(goals_file))));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn marks_proved_theorems() {
    let dir = temp_dir("status");
    let mut config = Config::new(dir.join(".lake/InfoView.md"));
    config.auto_open = false;
    let goals_file = config.goals_file.clone();
    let mut proxy = Proxy::start(config);

    let uri = "file:///tmp/C.lean";
    proxy.send([
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {
            "uri": uri, "languageId": "lean4", "version": 1,
            "text": "theorem two : 1 + 1 = 2 := rfl\n"}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentHighlight",
               "params": {"textDocument": {"uri": uri}, "position": {"line": 0, "character": 2}}}),
    ]);
    let is_diagnostics = |m: &Value| m["method"] == "textDocument/publishDiagnostics";
    let received = proxy.receive_until(|r| r.iter().any(is_diagnostics));

    let init = received
        .iter()
        .find(|m| m["id"] == 1)
        .expect("initialize response");
    assert_eq!(init["result"]["silent"], true, "silent support announced");

    let d = &received.iter().find(|m| is_diagnostics(m)).unwrap()["params"]["diagnostics"][0];
    assert_eq!(d["message"], "✅ Goals accomplished");
    assert_eq!(d["severity"], 4);
    assert_eq!(d["range"]["start"], json!({"line": 0, "character": 8}));
    assert_eq!(d["range"]["end"], json!({"line": 0, "character": 11}));

    let text = wait_for_file(&goals_file, |t| t.contains("✅ [1:1]("));
    assert!(text.contains("✅ 1"), "{text}");
    assert!(!text.contains("All messages"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
