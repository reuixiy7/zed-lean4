//! What the proxy threads share: the two output streams, the router for the
//! proxy's own requests, and the channels to the goals worker and hover timer.

use crate::document::Documents;
use crate::framing;
use crate::hover::Hover;
use crate::lsp::{self, Cursor, Diagnostic, RequestId, ResponseResult};
use crate::rpc::Session;
use crate::view::{Action, Hub, Reply};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GoalKind {
    /// Tactic goals at the cursor.
    Tactic,
    /// Expected type at the cursor.
    Term,
}

/// What a request of ours to the server is for.
pub enum Pending {
    Goal(GoalKind),
    RpcConnect(String),
    RpcGoal {
        kind: GoalKind,
        session: Session,
    },
    RpcDiagnostics(Session),
    RpcView(Session),
    RpcNavigation(Session),
    /// A cancelled RPC can still return references that we must release.
    DiscardRpc(Session),
    /// The goal for the client's hover request with this id.
    Hover(RequestId),
}

/// How to handle a response to one of our requests to the editor.
pub enum ClientPending {
    Ignore,
    ShowDocument {
        command_id: RequestId,
        path: PathBuf,
    },
}

pub struct Initialization {
    pub id: RequestId,
    pub completions: bool,
    pub view_commands: bool,
}

/// Events for the goals worker.
pub enum Event {
    Cursor,
    /// The document changed: request goals again.
    Changed {
        uri: String,
    },
    Diagnostics {
        uri: String,
        version: Option<i64>,
        diagnostics: Vec<Diagnostic>,
    },
    /// The first line Lean is still elaborating; `None` once done.
    Progress {
        uri: String,
        version: Option<i64>,
        line: Option<u64>,
        fatal: bool,
    },
    Goal {
        id: RequestId,
        kind: GoalKind,
        result: ResponseResult,
        session: Option<Session>,
    },
    Connected {
        id: RequestId,
        uri: String,
        result: ResponseResult,
    },
    InteractiveDiagnostics {
        id: RequestId,
        result: ResponseResult,
        session: Session,
    },
    ViewRequest {
        id: u64,
        action: Action,
        reply: Sender<Result<Reply, crate::lsp::ResponseError>>,
    },
    CancelView(u64),
    ViewResult {
        id: RequestId,
        result: ResponseResult,
        session: Session,
    },
    NavigationResult {
        id: RequestId,
        result: ResponseResult,
        session: Session,
    },
    Stopped(Sender<()>),
}

#[derive(Default)]
pub struct State {
    /// Client initialization request whose reply needs proxy capabilities.
    pub initialize_request: Option<Initialization>,
    /// Our requests to the server, by id.
    pub pending: HashMap<RequestId, Pending>,
    /// Our requests to the client, whose responses stay inside the proxy.
    pub client_pending: HashMap<RequestId, ClientPending>,
    /// Client hover requests receiving goals and/or Unicode input hints.
    pub hovers: HashMap<RequestId, Hover>,
    /// Mirrors of the open documents.
    pub documents: Documents,
    cursor: Option<Cursor>,
    generation: u64,
}

/// Identifies a goal snapshot, including moves away and back to the same position.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GoalTarget {
    pub cursor: Cursor,
    pub(crate) version: Option<i64>,
    generation: u64,
}

impl State {
    pub fn set_cursor(&mut self, cursor: Option<Cursor>) -> bool {
        if self.cursor == cursor {
            return false;
        }
        self.cursor = cursor;
        self.generation = self.generation.wrapping_add(1);
        true
    }

    pub fn document_changed(&mut self, uri: &str) {
        if self.cursor.as_ref().is_some_and(|c| c.uri == uri) {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub fn document_closed(&mut self, uri: &str) {
        if self.cursor.as_ref().is_some_and(|c| c.uri == uri) {
            self.set_cursor(None);
        }
    }
}

type Out = Mutex<Box<dyn Write + Send>>;

pub struct Shared {
    pub config: crate::Config,
    pub view: Arc<Hub>,
    pub view_enabled: bool,
    state: Mutex<State>,
    to_client: Out,
    to_server: Out,
    events: Sender<Event>,
    hover_deadlines: Sender<(Instant, RequestId)>,
    next_id: AtomicU64,
}

impl Shared {
    pub fn new(
        config: crate::Config,
        to_client: impl Write + Send + 'static,
        to_server: impl Write + Send + 'static,
        events: Sender<Event>,
        hover_deadlines: Sender<(Instant, RequestId)>,
    ) -> Self {
        Self {
            config,
            view: Arc::new(Hub::default()),
            view_enabled: false,
            state: Mutex::default(),
            to_client: Mutex::new(Box::new(to_client)),
            to_server: Mutex::new(Box::new(to_server)),
            events,
            hover_deadlines,
            next_id: AtomicU64::new(1),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn goal_target(&self) -> Option<GoalTarget> {
        let state = self.state();
        let cursor = state.cursor.clone()?;
        Some(GoalTarget {
            version: state.documents.get(&cursor.uri).map(|doc| doc.version),
            cursor,
            generation: state.generation,
        })
    }

    /// Also recognizes cancelled requests without retaining an unbounded set of ids.
    pub fn owns_request(&self, id: &RequestId) -> bool {
        id.own_sequence()
            .is_some_and(|n| n > 0 && n < self.next_id.load(Ordering::Relaxed))
    }

    pub fn write_client(&self, body: &[u8]) {
        write(&self.to_client, body, "client");
    }

    pub fn write_server(&self, body: &[u8]) {
        write(&self.to_server, body, "server");
    }

    pub fn send_client(&self, msg: &Value) {
        self.write_client(&encode(msg));
    }

    pub fn send_server(&self, msg: &Value) {
        self.write_server(&encode(msg));
    }

    pub fn event(&self, event: Event) {
        if self.config.infoview {
            let _ = self.events.send(event);
        }
    }

    pub fn hover_deadline(&self, at: Instant, id: RequestId) {
        let _ = self.hover_deadlines.send((at, id));
    }

    fn fresh_id(&self) -> RequestId {
        RequestId::own(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Sends a request of ours to the server; its response is routed by `pending`.
    pub fn request_server(&self, method: &str, params: Value, pending: Pending) -> RequestId {
        let id = self.fresh_id();
        self.state().pending.insert(id.clone(), pending);
        self.send_server(&lsp::request(&id, method, params));
        id
    }

    /// Sends a request of ours to the client; its response is not forwarded.
    pub fn request_client(&self, method: &str, params: Value) {
        self.request_client_with(method, params, ClientPending::Ignore);
    }

    pub fn request_client_with(&self, method: &str, params: Value, pending: ClientPending) {
        let id = self.fresh_id();
        self.state().client_pending.insert(id.clone(), pending);
        self.send_client(&lsp::request(&id, method, params));
    }

    /// Cancels those of our server requests that are still pending.
    pub fn cancel_server(&self, ids: impl IntoIterator<Item = RequestId>) {
        let cancelled: Vec<RequestId> = {
            let mut state = self.state();
            ids.into_iter()
                .filter(|id| match state.pending.remove(id) {
                    Some(
                        Pending::RpcGoal { session, .. }
                        | Pending::RpcDiagnostics(session)
                        | Pending::RpcView(session)
                        | Pending::RpcNavigation(session),
                    ) => {
                        state
                            .pending
                            .insert(id.clone(), Pending::DiscardRpc(session));
                        true
                    }
                    Some(Pending::DiscardRpc(session)) => {
                        state
                            .pending
                            .insert(id.clone(), Pending::DiscardRpc(session));
                        false
                    }
                    Some(_) => true,
                    None => false,
                })
                .collect()
        };
        for id in cancelled {
            self.send_server(&lsp::notification(
                "$/cancelRequest",
                json!({"id": id.to_value()}),
            ));
        }
    }

    pub fn discarded_rpc(&self, session: &Session) -> usize {
        self.state()
            .pending
            .values()
            .filter(|pending| matches!(pending, Pending::DiscardRpc(s) if s == session))
            .count()
    }

    /// Stop renewing abandoned sessions; Lean expires their remaining references.
    pub fn retire_rpc(&self, session: &Session) {
        self.state()
            .pending
            .retain(|_, pending| !matches!(pending, Pending::DiscardRpc(s) if s == session));
    }
}

fn encode(msg: &Value) -> Vec<u8> {
    serde_json::to_vec(msg).unwrap_or_default()
}

fn write(out: &Out, body: &[u8], side: &str) {
    let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = framing::write_raw(&mut *out, body) {
        log(&format!("write to {side} failed: {e}"));
    }
}

pub fn log(msg: &str) {
    eprintln!("[lean-proxy] {msg}");
}
