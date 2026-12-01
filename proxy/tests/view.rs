use lean_proxy::view::{self, Action, GoToKind, Reply, Source, ViewClient};
use lean_proxy::{Config, framing, run_with_view};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufReader, PipeWriter, Read, pipe};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);
const URI: &str = "file:///tmp/View.lean";
const SESSION: &str = "18446744073709551615";
const GOAL_INFO: &str = "/goals/tactic/goals/0/type/tag/0/info";
const TRACE_CHILDREN: &str = "/interactiveDiagnostics/0/message/tag/0/trace/children/lazy";

fn messages(input: impl Read + Send + 'static) -> Receiver<Value> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(input);
        while let Ok(Some(message)) = framing::read_message(&mut reader) {
            if tx.send(message.value()).is_err() {
                break;
            }
        }
    });
    rx
}

/// Drives the real proxy and worker through framed in-memory LSP streams.
/// Requests initiated by view actions stay under each test's control.
struct Harness {
    view: ViewClient,
    updates: Receiver<()>,
    client: Option<PipeWriter>,
    server: Option<PipeWriter>,
    run: Option<thread::JoinHandle<()>>,
    requests: Receiver<Value>,
    buffered: VecDeque<Value>,
    seen: Vec<Value>,
    _editor: Receiver<Value>,
    directory: PathBuf,
    enabled: bool,
}

impl Harness {
    fn new(name: &str, enabled: bool) -> Self {
        let directory =
            std::env::temp_dir().join(format!("lean-view-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let mut config = Config::new(directory.join("InfoView.md"));
        config.infoview = enabled;
        config.auto_open = false;
        config.hover = false;
        config.abbreviations = false;
        config.status = false;

        let (view, backend) = view::channel();
        let updates = view.subscribe();
        let (client_in, client) = pipe().unwrap();
        let (editor, client_out) = pipe().unwrap();
        let (server_requests, server_in) = pipe().unwrap();
        let (server_out, server) = pipe().unwrap();
        let run = thread::spawn(move || {
            run_with_view(
                config, client_in, client_out, server_in, server_out, backend,
            )
            .unwrap();
        });
        let mut harness = Self {
            view,
            updates,
            client: Some(client),
            server: Some(server),
            run: Some(run),
            requests: messages(server_requests),
            buffered: VecDeque::new(),
            seen: Vec::new(),
            _editor: messages(editor),
            directory,
            enabled,
        };
        harness.send(json!({"jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"capabilities":{}}}));
        harness.send(json!({"jsonrpc":"2.0", "method":"textDocument/didOpen",
            "params":{"textDocument":{"uri":URI,"languageId":"lean4","version":1,
                "text":"example : True := by\n  trivial"}}}));
        harness.cursor(0);
        harness
    }

    fn send(&mut self, message: Value) {
        framing::write_message(self.client.as_mut().unwrap(), &message).unwrap();
    }

    fn cursor(&mut self, line: u64) {
        self.send(json!({"jsonrpc":"2.0","id":100 + line,
            "method":"textDocument/documentHighlight","params":{
                "textDocument":{"uri":URI},"position":{"line":line,"character":2}}}));
    }

    fn respond(&mut self, request: &Value, value: Value) {
        framing::write_message(
            self.server.as_mut().unwrap(),
            &json!({"jsonrpc":"2.0","id":request["id"],"result":value}),
        )
        .unwrap();
    }

    /// Answers normal initialization and snapshot traffic. Action RPCs are
    /// intentionally left pending so tests can assert cancellation and lifetime.
    fn answer_default(&mut self, request: &Value) -> bool {
        let method = request["method"].as_str().unwrap_or_default();
        if method == "textDocument/didOpen" {
            framing::write_message(
                self.server.as_mut().unwrap(),
                &json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
                "params":{"uri":URI,"version":1,"diagnostics":[{
                    "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":4}},
                    "severity":3,"message":"root trace"
                }]}}),
            )
            .unwrap();
            return true;
        }
        let result = match method {
            "initialize" => {
                if self.enabled {
                    assert_eq!(
                        request["params"]["initializationOptions"]["hasWidgets"],
                        true
                    );
                } else {
                    assert!(request["params"]["initializationOptions"]["hasWidgets"].is_null());
                }
                json!({"capabilities":{}})
            }
            "textDocument/documentHighlight" => Value::Null,
            "$/lean/rpc/connect" => json!({"sessionId":SESSION}),
            "$/lean/rpc/call" => {
                assert_eq!(request["params"]["sessionId"], SESSION);
                match request["params"]["method"].as_str().unwrap_or_default() {
                    "Lean.Widget.getInteractiveGoals" => json!({"goals":[{
                        "hyps":[],"type":{"tag":[{"info":{"p":"goal-info"},"subexprPos":"0"},
                            {"text":"True"}]},"ctx":{"p":"goal-context"},"mvarId":"goal-1"
                    }]}),
                    "Lean.Widget.getInteractiveTermGoal" => Value::Null,
                    "Lean.Widget.getInteractiveDiagnostics" => json!([{
                        "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":4}},
                        "severity":3,"message":{"tag":[{"trace":{
                            "indent":0,"cls":"Demo","msg":{"text":"root trace"},
                            "collapsed":true,"children":{"lazy":{"p":"trace-root"}}
                        }},{"text":"root trace"}]}
                    }]),
                    _ => return false,
                }
            }
            _ => return false,
        };
        self.respond(request, result);
        true
    }

    fn read(&mut self, timeout: Duration) -> Value {
        let request = self.requests.recv_timeout(timeout).expect("server request");
        self.seen.push(request.clone());
        request
    }

    fn next(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.buffered.iter().position(&matches) {
            return self.buffered.remove(index).unwrap();
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let request = self.read(deadline.saturating_duration_since(Instant::now()));
            if matches(&request) {
                return request;
            }
            if !self.answer_default(&request) {
                self.buffered.push_back(request);
            }
        }
    }

    fn rpc(&mut self, method: &str) -> Value {
        self.next(|request| {
            request["method"] == "$/lean/rpc/call" && request["params"]["method"] == method
        })
    }

    fn ready(&mut self) -> Arc<view::Snapshot> {
        self.ready_at(0)
    }

    fn ready_at(&mut self, line: u64) -> Arc<view::Snapshot> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(snapshot) = self.view.latest()
                && snapshot.data.pointer(GOAL_INFO).is_some()
                && snapshot.data.pointer(TRACE_CHILDREN).is_some()
                && snapshot.data["stale"] == false
                && snapshot.data["target"]["position"]["line"] == line
            {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "structured snapshot was not published"
            );
            if let Ok(request) = self.requests.recv_timeout(Duration::from_millis(20)) {
                self.seen.push(request.clone());
                if !self.answer_default(&request) {
                    self.buffered.push_back(request);
                }
            }
        }
    }

    fn newer_than(&mut self, id: u64) -> Arc<view::Snapshot> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(snapshot) = self.view.latest()
                && snapshot.id > id
            {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "new snapshot was not published");
            if let Ok(request) = self.requests.recv_timeout(Duration::from_millis(20)) {
                self.seen.push(request.clone());
                if !self.answer_default(&request) {
                    self.buffered.push_back(request);
                }
            }
            let _ = self.updates.try_recv();
        }
    }

    fn released(&mut self, reference: &str) -> Value {
        self.next(|request| {
            request["method"] == "$/lean/rpc/release"
                && request["params"]["refs"]
                    .as_array()
                    .is_some_and(|refs| refs.iter().any(|value| value == &json!({"p":reference})))
        })
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // EOF stops the goals worker before its output directory is removed.
        drop(self.server.take());
        if let Some(run) = self.run.take() {
            let _ = run.join();
        }
        drop(self.client.take());
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn rpc_reply(ticket: &mut view::Ticket) -> (u64, Value) {
    match ticket
        .recv_timeout(TIMEOUT)
        .expect("view response")
        .expect("successful action")
    {
        Reply::Rpc { handle, value } => (handle, value),
        Reply::Released => panic!("expected an RPC result"),
    }
}

#[test]
fn view_inspects_navigates_and_expands_lazy_traces_with_explicit_release() {
    let mut harness = Harness::new("actions", true);
    let snapshot = harness.ready();
    assert!(snapshot.id > 0);
    assert_eq!(snapshot.data["target"]["uri"], URI);
    assert_eq!(snapshot.data["target"]["version"], 1);

    let mut inspect = harness.view.request(Action::Inspect {
        source: Source::Snapshot { id: snapshot.id },
        path: GOAL_INFO.into(),
    });
    let request = harness.rpc("Lean.Widget.InteractiveDiagnostics.infoToInteractive");
    assert_eq!(request["params"]["params"], json!({"p":"goal-info"}));
    let popup = json!({"type":{"tag":[{"info":{"p":"popup-info"}},
        {"text":"Prop"}]},"doc":"A proposition."});
    harness.respond(&request, popup.clone());
    let (popup_handle, popup_result) = rpc_reply(&mut inspect);
    assert_eq!(popup_result, popup);

    let mut navigate = harness.view.request(Action::Navigate {
        source: Source::Result {
            handle: popup_handle,
        },
        path: "/type/tag/0/info".into(),
        kind: GoToKind::Definition,
    });
    let request = harness.rpc("Lean.Widget.getGoToLocation");
    assert_eq!(
        request["params"]["params"],
        json!({"kind":"definition","info":{"p":"popup-info"}})
    );
    let locations = json!([{"targetUri":URI,
        "targetRange":{"start":{"line":0,"character":0},"end":{"line":0,"character":4}},
        "targetSelectionRange":{"start":{"line":0,"character":0},"end":{"line":0,"character":4}}}]);
    harness.respond(&request, locations.clone());
    let (navigation_handle, result) = rpc_reply(&mut navigate);
    assert_eq!(result, locations);

    let mut expand = harness.view.request(Action::ExpandTrace {
        source: Source::Snapshot { id: snapshot.id },
        path: TRACE_CHILDREN.into(),
    });
    let request = harness.rpc("Lean.Widget.lazyTraceChildrenToInteractive");
    assert_eq!(request["params"]["params"], json!({"p":"trace-root"}));
    let children = json!([{"tag":[{"expr":{"tag":[{"info":{"p":"trace-expr"}},
        {"text":"Nat"}]}},{"text":"Nat"}]}]);
    harness.respond(&request, children.clone());
    let (trace_handle, result) = rpc_reply(&mut expand);
    assert_eq!(result, children);

    for handle in [trace_handle, popup_handle, navigation_handle] {
        let mut release = harness.view.request(Action::Release { handle });
        assert!(matches!(
            release.recv_timeout(TIMEOUT).unwrap().unwrap(),
            Reply::Released
        ));
    }
    harness.released("trace-expr");
    harness.released("popup-info");

    let mut expired = harness.view.request(Action::Inspect {
        source: Source::Result {
            handle: popup_handle,
        },
        path: "/type/tag/0/info".into(),
    });
    assert_eq!(
        expired.recv_timeout(TIMEOUT).unwrap().unwrap_err().code,
        -32801
    );
}

#[test]
fn cancelled_view_calls_release_late_results_and_old_snapshots_are_rejected() {
    let mut harness = Harness::new("cancel-stale", true);
    let snapshot = harness.ready();
    let ticket = harness.view.request(Action::Inspect {
        source: Source::Snapshot { id: snapshot.id },
        path: GOAL_INFO.into(),
    });
    let request = harness.rpc("Lean.Widget.InteractiveDiagnostics.infoToInteractive");
    drop(ticket);
    harness.next(|message| {
        message["method"] == "$/cancelRequest" && message["params"]["id"] == request["id"]
    });
    // Cancellation cannot prevent Lean from returning already allocated values.
    harness.respond(
        &request,
        json!({"append":[
            {"tag":[{"info":{"p":"late-ref"}},{"text":"a"}]},
            {"tag":[{"info":{"p":"late-ref"}},{"text":"b"}]}
        ]}),
    );
    let release = harness.released("late-ref");
    assert_eq!(
        release["params"]["refs"],
        json!([{"p":"late-ref"},{"p":"late-ref"}])
    );

    let mut retained = harness.view.request(Action::Inspect {
        source: Source::Snapshot { id: snapshot.id },
        path: GOAL_INFO.into(),
    });
    let request = harness.rpc("Lean.Widget.InteractiveDiagnostics.infoToInteractive");
    harness.respond(
        &request,
        json!({"type":{"tag":[{"info":{"p":"retained-ref"}},
        {"text":"Nat"}]}}),
    );
    let (retained_handle, _) = rpc_reply(&mut retained);

    harness.cursor(1);
    let newer = harness.newer_than(snapshot.id);
    assert_ne!(newer.id, snapshot.id);
    let mut stale = harness.view.request(Action::Inspect {
        source: Source::Snapshot { id: snapshot.id },
        path: GOAL_INFO.into(),
    });
    assert_eq!(
        stale.recv_timeout(TIMEOUT).unwrap().unwrap_err().code,
        -32801
    );
    let mut stale_result = harness.view.request(Action::Inspect {
        source: Source::Result {
            handle: retained_handle,
        },
        path: "/type/tag/0/info".into(),
    });
    assert_eq!(
        stale_result
            .recv_timeout(TIMEOUT)
            .unwrap()
            .unwrap_err()
            .code,
        -32801
    );
    harness.released("retained-ref");
}

#[test]
fn interactive_diagnostics_refresh_on_messages_but_not_each_cursor_move() {
    let mut harness = Harness::new("diagnostic-lifecycle", true);
    harness.ready();
    for line in 1..=3 {
        harness.cursor(line);
        harness.ready_at(line);
    }
    // Allow a delayed debounce to fire: a cursor-only move must not schedule
    // a second file-wide interactive diagnostics request.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let Ok(request) = harness.requests.recv_timeout(Duration::from_millis(200)) else {
            break;
        };
        harness.seen.push(request.clone());
        if !harness.answer_default(&request) {
            harness.buffered.push_back(request);
        }
    }
    let requests = harness
        .seen
        .iter()
        .filter(|request| {
            request["method"] == "$/lean/rpc/call"
                && request["params"]["method"] == "Lean.Widget.getInteractiveDiagnostics"
        })
        .count();
    assert_eq!(requests, 1);

    framing::write_message(
        harness.server.as_mut().unwrap(),
        &json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
        "params":{"uri":URI,"version":1,"diagnostics":[{
            "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":4}},
            "severity":3,"message":"updated root trace"
        }]}}),
    )
    .unwrap();
    let refresh = harness.rpc("Lean.Widget.getInteractiveDiagnostics");
    assert_eq!(
        refresh["params"]["params"],
        json!({"lineRange":{"start":0,"end":1}})
    );
    assert!(harness.answer_default(&refresh));
    harness.ready_at(3);
}

#[test]
fn disabled_infoview_rejects_view_actions_without_contacting_lean_rpc() {
    let mut harness = Harness::new("disabled", false);
    let mut ticket = harness.view.request(Action::Inspect {
        source: Source::Snapshot { id: 1 },
        path: GOAL_INFO.into(),
    });
    assert_eq!(
        ticket.recv_timeout(TIMEOUT).unwrap().unwrap_err().code,
        -32803
    );
    // A forwarded ordinary request acts as a barrier after startup.
    harness.next(|request| request["method"] == "textDocument/documentHighlight");
    assert!(!harness.seen.iter().any(|request| {
        request["method"]
            .as_str()
            .is_some_and(|method| method.starts_with("$/lean/rpc/"))
    }));
    assert!(
        harness
            .requests
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    );
}
