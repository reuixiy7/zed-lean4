//! Cursor-following InfoView backend. RPC results keep their reference leases
//! until the displayed snapshot is replaced; Markdown is one consumer of the data.

use crate::infoview::{self, Goals, InteractiveDiagnostic, TermGoal};
use crate::lsp::{Diagnostic, RequestId, ResponseError, ResponseResult};
use crate::navigation;
use crate::render;
use crate::rpc::{self, References, Session};
use crate::shared::{Event, GoalKind, GoalTarget, Pending, Shared, log};
use crate::uri;
use crate::view::Controller;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(100);
const STALE_AFTER: Duration = Duration::from_millis(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_RETRY: Duration = Duration::from_secs(1);
const LINK_WRITE_DELAY: Duration = Duration::from_millis(50);

struct DiagnosticSnapshot {
    version: Option<i64>,
    diagnostics: Vec<Diagnostic>,
}

struct DiagnosticRequest {
    id: RequestId,
    target: GoalTarget,
    generation: u64,
    deadline: Instant,
}

struct Worker<'a> {
    shared: &'a Shared,
    target: Option<GoalTarget>,
    round: Option<GoalTarget>,
    file: String,
    diagnostics: HashMap<String, DiagnosticSnapshot>,
    interactive_diagnostics: Option<Vec<InteractiveDiagnostic>>,
    diagnostic_refs: Option<References>,
    diagnostic_request: Option<DiagnosticRequest>,
    diagnostic_generation: u64,
    diagnostics_at: Option<Instant>,
    diagnostics_supported: bool,
    interactions: Controller,
    navigation: navigation::Resolver,
    navigation_write_at: Option<Instant>,
    elaborating: HashMap<String, u64>,
    request_at: Option<Instant>,
    stale_at: Option<Instant>,
    timeout_at: Option<Instant>,
    keep_alive_at: Option<Instant>,
    write_at: Option<Instant>,
    outstanding: Vec<RequestId>,
    connecting: Option<RequestId>,
    session: Option<Session>,
    rpc_supported: bool,
    /// Worker errors are retried only after an edit, as in the official InfoView.
    stopped_uri: Option<String>,
    stopped: bool,
    /// A term answer can arrive before the primary goal; never mix snapshots.
    term: Option<(Option<TermGoal>, Option<References>)>,
    primary_arrived: bool,
    empty_primary: bool,
    retries: u32,
    shown: Goals,
    shown_refs: [Option<References>; 2],
    stale: bool,
    error: Option<ResponseError>,
    term_error: Option<ResponseError>,
    last_written: String,
}

pub fn worker(shared: &Shared, events: Receiver<Event>) {
    let mut worker = Worker::new(shared);
    loop {
        let wait = [
            worker.request_at,
            worker.stale_at,
            worker.timeout_at,
            worker.keep_alive_at,
            worker.write_at,
            worker.diagnostics_at,
            worker.diagnostic_request.as_ref().map(|r| r.deadline),
            worker.interactions.deadline(),
            worker.navigation.deadline(),
            worker.navigation_write_at,
        ]
        .into_iter()
        .flatten()
        .min()
        .map_or(Duration::MAX, |at| {
            at.saturating_duration_since(Instant::now())
        });
        match events.recv_timeout(wait) {
            Ok(event) => worker.on_event(event),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if worker.stopped {
            return;
        }
        // A steady stream of editor events must not starve keepalives, request
        // deadlines, debounced queries or output retries.
        worker.on_timeout();
    }
}

impl<'a> Worker<'a> {
    fn new(shared: &'a Shared) -> Self {
        Self {
            shared,
            target: None,
            round: None,
            file: String::new(),
            diagnostics: HashMap::new(),
            interactive_diagnostics: None,
            diagnostic_refs: None,
            diagnostic_request: None,
            diagnostic_generation: 0,
            diagnostics_at: None,
            diagnostics_supported: true,
            interactions: Controller::new(shared.view.clone()),
            navigation: navigation::Resolver::default(),
            navigation_write_at: None,
            elaborating: HashMap::new(),
            request_at: None,
            stale_at: None,
            timeout_at: None,
            keep_alive_at: None,
            write_at: None,
            outstanding: Vec::new(),
            connecting: None,
            session: None,
            rpc_supported: true,
            stopped_uri: None,
            stopped: false,
            term: None,
            primary_arrived: false,
            empty_primary: false,
            retries: 0,
            shown: Goals::default(),
            shown_refs: Default::default(),
            stale: false,
            error: None,
            term_error: None,
            last_written: String::new(),
        }
    }

    fn on_event(&mut self, event: Event) {
        // Client state changes before queued server replies are consumed.
        self.sync_target();
        match event {
            Event::Cursor => {}
            Event::Changed { uri } => {
                self.stopped_uri = self.stopped_uri.take().filter(|stopped| stopped != &uri);
                let version = self
                    .shared
                    .state()
                    .documents
                    .get(&uri)
                    .map(|doc| doc.version);
                self.diagnostics.retain(|key, snapshot| {
                    key != &uri || version.is_some_and(|v| snapshot.version == Some(v))
                });
                if version.is_none() {
                    self.elaborating.remove(&uri);
                }
                if self.is_cursor_uri(&uri) {
                    self.clear_interactive_diagnostics();
                }
                self.refresh(&uri);
            }
            Event::Diagnostics {
                uri,
                version,
                diagnostics,
            } => {
                let current = self
                    .shared
                    .state()
                    .documents
                    .get(&uri)
                    .map(|doc| doc.version);
                if current.is_some_and(|v| version.is_none_or(|reported| reported == v)) {
                    self.diagnostics.insert(
                        uri.clone(),
                        DiagnosticSnapshot {
                            version,
                            diagnostics,
                        },
                    );
                    if self.is_cursor_uri(&uri) {
                        self.clear_interactive_diagnostics();
                        self.diagnostics_at = Some(Instant::now() + DEBOUNCE);
                    }
                    // Diagnostic changes do not change the goal snapshot themselves.
                    self.write();
                }
            }
            Event::Progress {
                uri,
                version,
                line,
                fatal,
            } => {
                let current = self
                    .shared
                    .state()
                    .documents
                    .get(&uri)
                    .map(|doc| doc.version);
                if !current.is_some_and(|v| version.is_none_or(|reported| reported == v)) {
                    return;
                }
                if fatal && self.is_cursor_uri(&uri) {
                    self.failed(ResponseError {
                        code: -32901,
                        message: "Lean stopped processing this file; edit it to retry".into(),
                    });
                    return;
                }
                let was = match line {
                    Some(line) => self.elaborating.insert(uri.clone(), line),
                    None => self.elaborating.remove(&uri),
                };
                if was.is_some() && line.is_none() {
                    self.refresh(&uri);
                }
                if was != line && self.is_cursor_uri(&uri) {
                    self.write();
                }
            }
            Event::Goal {
                id,
                kind,
                result,
                session,
            } => self.on_goal(&id, kind, result, session),
            Event::Connected { id, uri, result } => self.on_connected(id, uri, result),
            Event::InteractiveDiagnostics {
                id,
                result,
                session,
            } => {
                self.on_interactive_diagnostics(id, result, session);
            }
            Event::ViewRequest { id, action, reply } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| self.shared.discarded_rpc(session) >= rpc::MAX_DISCARDED)
                {
                    self.cancel_round();
                    self.release_session();
                    self.stale = true;
                    self.request_goals();
                }
                self.interactions.request(self.shared, id, action, reply);
            }
            Event::CancelView(id) => self.interactions.cancel(self.shared, id),
            Event::ViewResult {
                id,
                result,
                session,
            } => {
                let fatal = result
                    .as_ref()
                    .err()
                    .filter(|error| error.reconnect() || error.stopped())
                    .cloned();
                let accepted = self.interactions.arrive(self.shared, id, result, session);
                if accepted && let Some(error) = fatal {
                    self.failed(error);
                }
            }
            Event::NavigationResult {
                id,
                result,
                session,
            } => {
                let fatal = result
                    .as_ref()
                    .err()
                    .filter(|error| error.reconnect() || error.stopped())
                    .cloned();
                if self.navigation.arrive(self.shared, id, result, session) {
                    if let Some(error) = fatal {
                        self.failed(error);
                    } else {
                        self.navigation_write_at
                            .get_or_insert(Instant::now() + LINK_WRITE_DELAY);
                    }
                }
            }
            Event::Stopped(done) => {
                // The stream has closed: the server already owns cleanup, and
                // cancellation/release notifications would write to a broken pipe.
                self.outstanding.clear();
                self.shared.state().pending.clear();
                self.connecting = None;
                self.round = None;
                self.term = None;
                self.shown_refs = Default::default();
                self.session = None;
                self.keep_alive_at = None;
                self.stale_at = None;
                self.timeout_at = None;
                self.request_at = None;
                self.stopped = true;
                self.navigation.stop();
                self.navigation_write_at = None;
                self.interactions.stop(self.shared, false);
                self.diagnostic_request = None;
                self.diagnostic_refs = None;
                self.interactive_diagnostics = None;
                self.diagnostics_at = None;
                self.stale = true;
                self.error = Some(ResponseError {
                    code: -32901,
                    message: "Lean language server stopped".into(),
                });
                self.write();
                let _ = done.send(());
            }
        }
    }

    fn is_cursor_uri(&self, uri: &str) -> bool {
        self.target.as_ref().is_some_and(|t| t.cursor.uri == uri)
    }

    fn release_term(&mut self) {
        if let Some((_, Some(refs))) = self.term.take() {
            refs.release(self.shared);
        }
    }

    fn release_shown(&mut self) {
        self.navigation.clear(self.shared);
        self.navigation_write_at = None;
        self.interactions.stop(self.shared, true);
        for refs in self.shown_refs.iter_mut().filter_map(Option::take) {
            refs.release(self.shared);
        }
    }

    fn cancel_round(&mut self) {
        self.shared.cancel_server(self.outstanding.drain(..));
        if let Some(id) = self.connecting.take() {
            self.shared.cancel_server([id]);
        }
        self.release_term();
        self.round = None;
        self.primary_arrived = false;
        self.empty_primary = false;
        self.stale_at = None;
        self.timeout_at = None;
        self.term_error = None;
    }

    fn release_session(&mut self) {
        self.clear_interactive_diagnostics();
        self.release_shown();
        self.release_term();
        if let Some(session) = self.session.take() {
            self.shared.retire_rpc(&session);
        }
        self.keep_alive_at = None;
    }

    fn sync_target(&mut self) {
        let target = self.shared.goal_target();
        if target == self.target {
            return;
        }
        self.navigation.clear(self.shared);
        self.navigation_write_at = None;
        self.cancel_round();
        if self.target.as_ref().map(|t| &t.cursor.uri) != target.as_ref().map(|t| &t.cursor.uri) {
            self.release_session();
            self.shown = Goals::default();
        }
        self.target = target;
        self.file = self
            .target
            .as_ref()
            .map_or_else(String::new, |t| uri::display_name(&t.cursor.uri));
        self.request_at = self.target.as_ref().map(|_| Instant::now() + DEBOUNCE);
        self.stale = true;
        self.error = None;
        self.retries = 0;
        if self.target.is_none() {
            self.diagnostics_at = None;
        }
        self.write();
    }

    fn refresh(&mut self, uri: &str) {
        if self.is_cursor_uri(uri) && !self.stopped {
            let at = Instant::now() + DEBOUNCE;
            self.request_at = Some(self.request_at.map_or(at, |old| old.min(at)));
        }
    }

    fn on_timeout(&mut self) {
        self.sync_target();
        let now = Instant::now();
        self.interactions.tick(self.shared);
        if self.navigation.tick(self.shared) {
            self.navigation_write_at
                .get_or_insert(now + LINK_WRITE_DELAY);
        }
        if self
            .session
            .as_ref()
            .is_some_and(|session| self.shared.discarded_rpc(session) >= rpc::MAX_DISCARDED)
        {
            self.stale = true;
            self.request_goals();
        }
        if self
            .diagnostic_request
            .as_ref()
            .is_some_and(|r| r.deadline <= now)
            && let Some(request) = self.diagnostic_request.take()
        {
            self.shared.cancel_server([request.id]);
        }
        if self.diagnostics_at.is_some_and(|at| at <= now) {
            self.diagnostics_at = None;
            self.request_diagnostics();
        }
        if self.keep_alive_at.is_some_and(|at| at <= now) {
            if let Some(session) = &self.session {
                session.keep_alive(self.shared);
            }
            self.keep_alive_at = self.session.as_ref().map(|_| now + rpc::KEEP_ALIVE);
        }
        if self.stale_at.is_some_and(|at| at <= now) {
            self.stale_at = None;
            self.stale = true;
            self.write();
        }
        if self.timeout_at.is_some_and(|at| at <= now) {
            self.cancel_round();
            self.error = Some(ResponseError::invalid(
                "Timed out waiting for Lean InfoView",
            ));
            self.stale = true;
            self.write();
        }
        if self.request_at.is_some_and(|at| at <= now) {
            self.request_at = None;
            self.request_goals();
        }
        if self.write_at.is_some_and(|at| at <= now) {
            self.write();
        }
        if self.navigation_write_at.is_some_and(|at| at <= now) {
            self.navigation_write_at = None;
            self.write();
        }
    }

    fn on_connected(&mut self, id: RequestId, uri: String, result: ResponseResult) {
        if self.connecting.as_ref() != Some(&id) {
            return;
        }
        self.connecting = None;
        if !self.is_cursor_uri(&uri) {
            return;
        }
        match result.and_then(|value| Session::connected(uri, value)) {
            Ok(session) => {
                self.session = Some(session);
                self.keep_alive_at = Some(Instant::now() + rpc::KEEP_ALIVE);
                self.send_goals();
                self.diagnostics_at = Some(Instant::now() + DEBOUNCE);
            }
            Err(error) => self.failed(error),
        }
    }

    fn failed(&mut self, error: ResponseError) {
        if error.unsupported() && self.rpc_supported {
            self.cancel_round();
            self.release_session();
            self.rpc_supported = false;
            self.request_goals();
        } else if error.reconnect() || error.modified() {
            self.cancel_round();
            if error.reconnect() {
                self.release_session();
            }
            self.stale = true;
            self.retries = self.retries.saturating_add(1);
            self.request_at = self
                .target
                .as_ref()
                .map(|_| Instant::now() + DEBOUNCE.saturating_mul(self.retries.min(10)));
        } else {
            self.cancel_round();
            self.request_at = None;
            if error.stopped() {
                self.stopped_uri = self.target.as_ref().map(|t| t.cursor.uri.clone());
                self.release_session();
            }
            self.error = Some(error);
            self.stale = true;
        }
        self.write();
    }

    fn on_goal(
        &mut self,
        id: &RequestId,
        kind: GoalKind,
        result: ResponseResult,
        session: Option<Session>,
    ) {
        // Even rejected/cancelled results can contain newly allocated references.
        let refs = result
            .as_ref()
            .ok()
            .zip(session.as_ref())
            .map(|(value, session)| References::new(session.clone(), value));
        if self.round != self.shared.goal_target() || !self.outstanding.contains(id) {
            if let Some(refs) = refs {
                refs.release(self.shared);
            }
            return;
        }
        self.outstanding.retain(|pending| pending != id);
        let interactive = session.is_some();
        match kind {
            GoalKind::Tactic => {
                let result = result.and_then(|value| {
                    infoview::parse_tactic(value, interactive).map_err(ResponseError::invalid)
                });
                match result {
                    Ok(tactic) => {
                        // No tactic state can still mean a useful term type.
                        // Keep the previous snapshot until that answer arrives.
                        if tactic.is_none() {
                            if let Some(refs) = refs {
                                refs.release(self.shared);
                            }
                            self.primary_arrived = true;
                            self.empty_primary = true;
                            self.stale = true;
                            self.publish_term();
                            if self.outstanding.is_empty() {
                                self.stale_at = None;
                                self.timeout_at = None;
                            }
                            self.write();
                            return;
                        }
                        self.release_shown();
                        self.shown = Goals { tactic, term: None };
                        self.shown_refs[0] = refs;
                        self.primary_arrived = true;
                        self.stale_at = None;
                        self.stale = false;
                        self.error = None;
                        self.retries = 0;
                        self.publish_term();
                    }
                    Err(error) => {
                        if let Some(refs) = refs {
                            refs.release(self.shared);
                        }
                        self.failed(error);
                        return;
                    }
                }
            }
            GoalKind::Term => {
                let result = result.and_then(|value| {
                    infoview::parse_term(value, interactive).map_err(ResponseError::invalid)
                });
                match result {
                    Ok(term) => {
                        self.term = Some((term, refs));
                        if self.primary_arrived {
                            self.publish_term();
                        }
                    }
                    Err(error) => {
                        if let Some(refs) = refs {
                            refs.release(self.shared);
                        }
                        if error.unsupported()
                            || error.reconnect()
                            || error.modified()
                            || error.stopped()
                        {
                            self.failed(error);
                            return;
                        }
                        // An auxiliary failure must not discard a valid primary
                        // goal that is already shown or still on its way.
                        self.term_error = Some(ResponseError {
                            code: error.code,
                            message: format!("Expected type: {}", error.message),
                        });
                    }
                }
            }
        }
        if self.outstanding.is_empty() {
            self.timeout_at = None;
        }
        self.write();
    }

    fn publish_term(&mut self) {
        if let Some((term, refs)) = self.term.take() {
            if self.empty_primary {
                let processing = self
                    .target
                    .as_ref()
                    .is_some_and(|target| self.elaborating.contains_key(&target.cursor.uri));
                if term.is_none() && processing {
                    if let Some(refs) = refs {
                        refs.release(self.shared);
                    }
                    return;
                }
                self.release_shown();
                self.shown = Goals::default();
                self.empty_primary = false;
                self.stale = false;
                self.stale_at = None;
                self.error = None;
            }
            if let Some(old) = self.shown_refs[1].take() {
                self.navigation.clear(self.shared);
                self.navigation_write_at = None;
                old.release(self.shared);
            }
            self.shown.term = term;
            self.shown_refs[1] = refs;
        }
    }

    fn request_goals(&mut self) {
        self.sync_target();
        self.cancel_round();
        self.navigation.clear(self.shared);
        self.navigation_write_at = None;
        self.request_at = None;
        let Some(target) = self.target.clone() else {
            return;
        };
        if self.stopped || self.stopped_uri.as_ref() == Some(&target.cursor.uri) {
            return;
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| self.shared.discarded_rpc(s) >= rpc::MAX_DISCARDED)
        {
            self.release_session();
        }
        self.round = Some(target.clone());
        self.stale_at = Some(Instant::now() + STALE_AFTER);
        self.timeout_at = Some(Instant::now() + REQUEST_TIMEOUT);
        if self.rpc_supported && self.session.is_none() {
            self.connecting = Some(self.shared.request_server(
                "$/lean/rpc/connect",
                json!({"uri": target.cursor.uri}),
                Pending::RpcConnect(target.cursor.uri),
            ));
        } else {
            self.send_goals();
        }
        self.write();
    }

    fn send_goals(&mut self) {
        let Some(target) = &self.round else {
            return;
        };
        for (kind, rpc_method, plain_method) in [
            (
                GoalKind::Tactic,
                "Lean.Widget.getInteractiveGoals",
                "$/lean/plainGoal",
            ),
            (
                GoalKind::Term,
                "Lean.Widget.getInteractiveTermGoal",
                "$/lean/plainTermGoal",
            ),
        ] {
            let id = if let Some(session) = &self.session {
                self.shared.request_server(
                    "$/lean/rpc/call",
                    session.call(&target.cursor, rpc_method),
                    Pending::RpcGoal {
                        kind,
                        session: session.clone(),
                    },
                )
            } else {
                self.shared.request_server(
                    plain_method,
                    target.cursor.params(),
                    Pending::Goal(kind),
                )
            };
            self.outstanding.push(id);
        }
    }

    fn clear_interactive_diagnostics(&mut self) {
        self.navigation.clear(self.shared);
        self.navigation_write_at = None;
        self.interactions.stop(self.shared, true);
        if let Some(request) = self.diagnostic_request.take() {
            self.shared.cancel_server([request.id]);
        }
        if let Some(refs) = self.diagnostic_refs.take() {
            refs.release(self.shared);
        }
        self.interactive_diagnostics = None;
        self.diagnostic_generation = self.diagnostic_generation.wrapping_add(1);
        self.diagnostics_at = None;
    }

    /// Diagnostics have a file/version lifecycle, independent of cursor rounds.
    /// Request only the known diagnostic span, rather than waiting for the whole
    /// file on older Lean versions.
    fn request_diagnostics(&mut self) {
        let (Some(target), Some(session)) = (&self.target, &self.session) else {
            return;
        };
        if !self.diagnostics_supported || self.stopped || self.diagnostic_request.is_some() {
            return;
        }
        let Some(snapshot) = self.diagnostics.get(&target.cursor.uri) else {
            return;
        };
        let Some(end) = snapshot
            .diagnostics
            .iter()
            .map(|d| d.end_line.saturating_add(1))
            .max()
        else {
            return;
        };
        let id = self.shared.request_server(
            "$/lean/rpc/call",
            session.call_with(
                &target.cursor,
                "Lean.Widget.getInteractiveDiagnostics",
                json!({"lineRange": {"start": 0, "end": end}}),
            ),
            Pending::RpcDiagnostics(session.clone()),
        );
        self.diagnostic_request = Some(DiagnosticRequest {
            id,
            target: target.clone(),
            generation: self.diagnostic_generation,
            deadline: Instant::now() + REQUEST_TIMEOUT,
        });
    }

    fn on_interactive_diagnostics(
        &mut self,
        id: RequestId,
        result: ResponseResult,
        session: Session,
    ) {
        let refs = result
            .as_ref()
            .ok()
            .map(|v| References::new(session.clone(), v));
        let valid = self.diagnostic_request.as_ref().is_some_and(|request| {
            request.id == id
                && request.generation == self.diagnostic_generation
                && self.session.as_ref() == Some(&session)
                && self.target.as_ref().is_some_and(|target| {
                    target.cursor.uri == request.target.cursor.uri
                        && target.version == request.target.version
                })
        });
        if !valid {
            if let Some(refs) = refs {
                refs.release(self.shared);
            }
            return;
        }
        self.diagnostic_request = None;
        match result {
            Ok(value) => match serde_json::from_value::<Vec<InteractiveDiagnostic>>(value) {
                Ok(messages) if !messages.is_empty() => {
                    self.navigation.clear(self.shared);
                    self.navigation_write_at = None;
                    self.interactions.stop(self.shared, true);
                    if let Some(old) = self.diagnostic_refs.take() {
                        old.release(self.shared);
                    }
                    self.interactive_diagnostics = Some(messages);
                    self.diagnostic_refs = refs;
                }
                parsed => {
                    if let Err(error) = parsed {
                        log(&format!("invalid interactive diagnostics: {error}"));
                    }
                    if let Some(refs) = refs {
                        refs.release(self.shared);
                    }
                }
            },
            Err(error) => {
                if error.unsupported() {
                    self.diagnostics_supported = false;
                } else if error.reconnect() || error.stopped() {
                    self.failed(error);
                    return;
                }
                // Header/import errors may only have plain diagnostics. A richer
                // message request must never hide them or mark valid goals failed.
            }
        }
        self.write();
    }

    fn write(&mut self) {
        if self.target != self.shared.goal_target() {
            return;
        }
        let diagnostics = self
            .target
            .as_ref()
            .and_then(|target| self.diagnostics.get(&target.cursor.uri))
            .filter(|snapshot| {
                self.target.as_ref().is_some_and(|target| {
                    target
                        .version
                        .is_some_and(|version| snapshot.version.is_none_or(|v| v == version))
                })
            })
            .map_or(&[][..], |snapshot| snapshot.diagnostics.as_slice());
        let error = self.error.as_ref().or(self.term_error.as_ref());
        if self.shared.view_enabled {
            let snapshot = self.shared.view.publish(json!({
            "schemaVersion": 1,
                "sessionId": self.session.as_ref().map(|session| &session.id),
            "target": self.target.as_ref().map(|target| json!({
                "uri": target.cursor.uri,
                "position": target.cursor.pos,
                "version": target.version,
            })),
            "file": self.file,
            "goals": self.shown,
            "diagnostics": diagnostics,
            "interactiveDiagnostics": self.interactive_diagnostics,
            "stale": self.stale,
                "error": self.error,
                "termError": self.term_error,
            "elaborating": self.target.as_ref().and_then(|target| self.elaborating.get(&target.cursor.uri)),
            "filters": self.shared.config.goal_filters,
            "capabilities": {
                    "inspect": self.session.is_some() && !self.stale && !self.stopped && self.error.is_none(),
                    "navigate": self.session.is_some() && !self.stale && !self.stopped && self.error.is_none(),
                    "expandTrace": self.session.is_some() && !self.stale && !self.stopped && self.error.is_none(),
            },
        }));
            self.interactions.sync(
                self.shared,
                self.target.clone(),
                self.session.clone(),
                snapshot,
            );
        }
        // Clone only buffers needed for links, and release the editor-state lock
        // before rendering. Unopened targets use a line-only link, avoiding disk
        // reads and keeping UTF-16 columns from being mistaken for Zed columns.
        let mut buffers = render::SourceBuffers::new();
        {
            let state = self.shared.state();
            for uri in self.target.iter().map(|target| &target.cursor.uri).chain(
                self.navigation
                    .definitions()
                    .values()
                    .flatten()
                    .map(|location| &location.target_uri),
            ) {
                if let Some(document) = state.documents.get(uri) {
                    buffers
                        .entry(uri.clone())
                        .or_insert_with(|| document.clone());
                }
            }
        }
        let mut references = Vec::new();
        let text = match &self.target {
            None => render::PLACEHOLDER.to_owned(),
            Some(target) => {
                let cursor = &target.cursor;
                let mut links = render::Links::new(
                    &cursor.uri,
                    &self.shared.config.goals_file,
                    &buffers,
                    self.navigation.definitions(),
                );
                let text = render::render(
                    &render::View {
                        file: &self.file,
                        line: cursor.pos.line,
                        character: cursor.pos.character,
                        elaborating: self.elaborating.get(&cursor.uri).copied(),
                        stale: self.stale,
                        goals: &self.shown,
                        filters: &self.shared.config.goal_filters,
                        error,
                        diagnostics,
                        interactive_diagnostics: self.interactive_diagnostics.as_deref(),
                    },
                    &mut links,
                );
                references = links.into_references();
                text
            }
        };
        if !self.stale
            && !self.stopped
            && self.error.is_none()
            && self.outstanding.is_empty()
            && self.request_at.is_none()
            && let (Some(target), Some(session)) = (&self.target, &self.session)
        {
            self.navigation
                .update(self.shared, target, session, references);
        }
        self.write_at = None;
        if text != self.last_written {
            if write_file(&self.shared.config.goals_file, &text) {
                self.last_written = text;
            } else {
                self.write_at = Some(Instant::now() + WRITE_RETRY);
            }
        }
    }
}

fn write_file(path: &Path, text: &str) -> bool {
    match std::fs::write(path, text) {
        Ok(()) => true,
        Err(error) => {
            log(&format!("cannot write {}: {error}", path.display()));
            false
        }
    }
}

pub fn prepare(path: &Path) {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        log(&format!("cannot create {}: {error}", parent.display()));
    }
    write_file(path, render::PLACEHOLDER);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infoview::TacticGoals;
    use crate::lsp::{Cursor, Position};
    use serde_json::Value;
    use std::io::{self, Write};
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
    impl Output {
        fn messages(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap().clone();
            let mut reader = io::Cursor::new(bytes);
            let mut out = Vec::new();
            while let Some(msg) = crate::framing::read_message(&mut reader).unwrap() {
                out.push(msg.value());
            }
            out
        }
    }
    struct Fixture {
        shared: Shared,
        output: Output,
    }
    impl Fixture {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("lean-goals-{name}-{}.md", std::process::id()));
            let output = Output::default();
            let shared = Shared::new(
                crate::Config::new(path),
                io::sink(),
                output.clone(),
                mpsc::channel().0,
                mpsc::channel().0,
            );
            Self { shared, output }
        }
        fn open(&self, uri: &str, version: i64) {
            self.shared.state().documents.open(&json!({"textDocument": {
                "uri": uri, "text": "example : True := by\n  trivial", "version": version,
            }}));
        }
        fn cursor(&self, uri: &str, character: u64) {
            self.shared.state().set_cursor(Some(Cursor {
                uri: uri.into(),
                pos: Position { line: 1, character },
            }));
        }
        fn edit(&self, uri: &str, version: i64) {
            let mut state = self.shared.state();
            state
                .documents
                .change(&json!({"textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": "changed"}]}));
            state.document_changed(uri);
        }
        fn plain_worker(&self) -> Worker<'_> {
            let mut worker = Worker::new(&self.shared);
            worker.rpc_supported = false;
            worker
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.shared.config.goals_file);
        }
    }
    fn answer(worker: &mut Worker<'_>, id: &RequestId, kind: GoalKind, value: Value) {
        worker.on_event(Event::Goal {
            id: id.clone(),
            kind,
            result: Ok(value),
            session: None,
        });
    }
    fn finish(worker: &mut Worker<'_>, label: &str) {
        let ids = worker.outstanding.clone();
        answer(worker, &ids[0], GoalKind::Tactic, json!({"goals": [label]}));
        answer(worker, &ids[1], GoalKind::Term, Value::Null);
    }

    #[test]
    fn delayed_answers_cannot_cross_files_or_versions() {
        let fixture = Fixture::new("snapshot");
        fixture.open("file:///A.lean", 1);
        fixture.open("file:///B.lean", 1);
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        let old = worker.outstanding.clone();
        fixture.cursor("file:///B.lean", 2);
        answer(
            &mut worker,
            &old[0],
            GoalKind::Tactic,
            json!({"goals": ["FROM_A"]}),
        );
        assert!(worker.shown.tactic.is_none());
        worker.request_goals();
        finish(&mut worker, "FROM_B");
        assert!(worker.last_written.contains("B.lean:2:3"));
        assert!(!worker.last_written.contains("FROM_A"));
        worker.request_goals();
        let old = worker.outstanding.clone();
        fixture.edit("file:///B.lean", 2);
        answer(
            &mut worker,
            &old[0],
            GoalKind::Tactic,
            json!({"goals": ["OLD_VERSION"]}),
        );
        assert!(!worker.last_written.contains("OLD_VERSION"));
        worker.request_goals();
        finish(&mut worker, "NEW_VERSION");
        assert!(worker.last_written.contains("NEW_VERSION"));
    }

    #[test]
    fn moving_away_and_back_does_not_revalidate_old_answers() {
        let fixture = Fixture::new("generation");
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        let old = worker.outstanding.clone();
        fixture.cursor("file:///A.lean", 3);
        fixture.cursor("file:///A.lean", 2);
        answer(
            &mut worker,
            &old[0],
            GoalKind::Tactic,
            json!({"goals": ["OLD"]}),
        );
        assert!(worker.shown.tactic.is_none());
    }

    #[test]
    fn primary_goal_does_not_wait_for_term_or_mix_its_previous_context() {
        let fixture = Fixture::new("primary-first");
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        let ids = worker.outstanding.clone();
        answer(
            &mut worker,
            &ids[0],
            GoalKind::Tactic,
            json!({"goals": ["⊢ A"]}),
        );
        answer(
            &mut worker,
            &ids[1],
            GoalKind::Term,
            json!({"goal": "OLD_TERM"}),
        );
        worker.request_goals();
        let ids = worker.outstanding.clone();
        answer(
            &mut worker,
            &ids[0],
            GoalKind::Tactic,
            json!({"goals": ["⊢ B"]}),
        );
        assert!(worker.last_written.contains("⊢ B"));
        assert!(!worker.last_written.contains("OLD_TERM"));
        assert!(!worker.stale);
        answer(
            &mut worker,
            &ids[1],
            GoalKind::Term,
            json!({"goal": "NEW_TERM"}),
        );
        assert!(worker.last_written.contains("NEW_TERM"));
    }

    #[test]
    fn null_while_elaborating_retains_goals_but_term_information_can_replace_them() {
        let fixture = Fixture::new("processing");
        fixture.open("file:///A.lean", 1);
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        finish(&mut worker, "OLD");
        worker.elaborating.insert("file:///A.lean".into(), 1);
        worker.request_goals();
        let ids = worker.outstanding.clone();
        answer(&mut worker, &ids[0], GoalKind::Tactic, Value::Null);
        answer(&mut worker, &ids[1], GoalKind::Term, Value::Null);
        assert!(worker.last_written.contains("OLD"));
        assert!(worker.stale);
        worker.request_goals();
        let ids = worker.outstanding.clone();
        answer(&mut worker, &ids[0], GoalKind::Tactic, Value::Null);
        answer(
            &mut worker,
            &ids[1],
            GoalKind::Term,
            json!({"goal": "NEW_TERM"}),
        );
        assert!(worker.last_written.contains("NEW_TERM"));
        assert!(!worker.last_written.contains("OLD"));
    }

    #[test]
    fn absent_tactic_waits_for_term_before_reporting_no_information() {
        let fixture = Fixture::new("term-without-tactic");
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        finish(&mut worker, "OLD");
        worker.request_goals();
        let ids = worker.outstanding.clone();
        answer(&mut worker, &ids[0], GoalKind::Tactic, Value::Null);
        assert!(worker.last_written.contains("OLD"));
        assert!(!worker.last_written.contains("No info"));
        answer(&mut worker, &ids[1], GoalKind::Term, json!({"goal":"TERM"}));
        assert!(worker.last_written.contains("TERM"));
        assert!(!worker.last_written.contains("OLD"));
        worker.request_goals();
        let ids = worker.outstanding.clone();
        answer(&mut worker, &ids[1], GoalKind::Term, Value::Null);
        answer(&mut worker, &ids[0], GoalKind::Tactic, Value::Null);
        assert!(worker.last_written.contains("No info at cursor"));
        assert!(!worker.stale);
    }

    #[test]
    fn request_error_is_not_no_information_and_preserves_snapshot() {
        let fixture = Fixture::new("error");
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        finish(&mut worker, "OLD");
        worker.request_goals();
        let id = worker.outstanding[0].clone();
        worker.on_goal(
            &id,
            GoalKind::Tactic,
            Err(ResponseError::invalid("elaboration failed")),
            None,
        );
        assert!(worker.last_written.contains("elaboration failed"));
        assert!(worker.last_written.contains("OLD"));
        assert!(!worker.last_written.contains("No info"));
        worker.request_goals();
        finish(&mut worker, "RECOVERED");
        assert!(worker.error.is_none());
        assert!(worker.last_written.contains("RECOVERED"));
    }

    #[test]
    fn auxiliary_failure_does_not_cancel_a_valid_primary_goal() {
        for term_first in [false, true] {
            let fixture = Fixture::new(if term_first {
                "term-first-error"
            } else {
                "term-last-error"
            });
            fixture.cursor("file:///A.lean", 2);
            let mut worker = fixture.plain_worker();
            worker.request_goals();
            let ids = worker.outstanding.clone();
            if !term_first {
                answer(
                    &mut worker,
                    &ids[0],
                    GoalKind::Tactic,
                    json!({"goals":["PRIMARY"]}),
                );
            }
            worker.on_goal(
                &ids[1],
                GoalKind::Term,
                Err(ResponseError::invalid("cannot infer type")),
                None,
            );
            if term_first {
                assert!(worker.outstanding.contains(&ids[0]));
                answer(
                    &mut worker,
                    &ids[0],
                    GoalKind::Tactic,
                    json!({"goals":["PRIMARY"]}),
                );
            }
            assert!(worker.last_written.contains("PRIMARY"));
            assert!(
                worker
                    .last_written
                    .contains("Expected type: cannot infer type")
            );
            assert!(worker.outstanding.is_empty());
        }
    }

    #[test]
    fn request_timeout_cancels_pending_work_without_automatic_busy_retry() {
        let fixture = Fixture::new("request-timeout");
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        worker.timeout_at = Some(Instant::now());
        worker.on_timeout();
        assert!(worker.outstanding.is_empty());
        assert!(fixture.shared.state().pending.is_empty());
        assert!(worker.last_written.contains("Timed out"));
        assert!(worker.request_at.is_none());
    }

    #[test]
    fn repeated_cancelled_calls_rotate_the_session_and_closing_stops_keepalive() {
        let fixture = Fixture::new("rotate-session");
        let uri = "file:///A.lean";
        fixture.open(uri, 1);
        fixture.cursor(uri, 2);
        let mut worker = Worker::new(&fixture.shared);
        worker.request_goals();
        let id = worker.connecting.clone().unwrap();
        worker.on_connected(id, uri.into(), Ok(json!({"sessionId":"old"})));
        for _ in 0..rpc::MAX_DISCARDED / 2 {
            worker.request_goals();
        }
        assert!(worker.session.is_none());
        assert!(worker.connecting.is_some());
        assert!(fixture.shared.state().pending.len() < rpc::MAX_DISCARDED);
        let id = worker.connecting.clone().unwrap();
        worker.on_connected(id, uri.into(), Ok(json!({"sessionId":"new"})));
        assert!(worker.keep_alive_at.is_some());
        {
            let mut state = fixture.shared.state();
            state.documents.close(&json!({"textDocument":{"uri":uri}}));
            state.document_closed(uri);
        }
        worker.on_event(Event::Changed { uri: uri.into() });
        assert!(worker.session.is_none());
        assert!(worker.keep_alive_at.is_none());
        assert_eq!(worker.last_written, render::PLACEHOLDER);
    }

    #[test]
    fn interactive_cancellations_rotate_without_waiting_for_cursor_movement() {
        let fixture = Fixture::new("view-rotate");
        let uri = "file:///A.lean";
        fixture.open(uri, 1);
        fixture.cursor(uri, 2);
        let mut worker = Worker::new(&fixture.shared);
        worker.request_goals();
        let id = worker.connecting.clone().unwrap();
        worker.on_connected(id, uri.into(), Ok(json!({"sessionId":"old"})));
        let session = worker.session.clone().unwrap();
        for _ in 0..rpc::MAX_DISCARDED {
            let id = fixture.shared.request_server(
                "$/lean/rpc/call",
                Value::Null,
                Pending::RpcView(session.clone()),
            );
            fixture.shared.cancel_server([id]);
        }
        worker.on_timeout();
        assert!(worker.session.is_none());
        assert!(worker.connecting.is_some());
        assert_eq!(fixture.shared.discarded_rpc(&session), 0);
        assert!(worker.stale);
    }

    #[test]
    fn stale_interactive_diagnostics_release_references_and_ignore_old_worker_errors() {
        let fixture = Fixture::new("late-diagnostics");
        let uri = "file:///A.lean";
        fixture.open(uri, 1);
        fixture.cursor(uri, 2);
        let mut worker = Worker::new(&fixture.shared);
        worker.request_goals();
        let id = worker.connecting.clone().unwrap();
        worker.on_connected(id, uri.into(), Ok(json!({"sessionId":"current"})));
        let session = worker.session.clone().unwrap();
        worker.on_interactive_diagnostics(
            RequestId::own(999),
            Ok(json!([{"p":"late"},{"p":"late"}])),
            session.clone(),
        );
        let output = fixture.output.messages();
        assert!(
            output
                .iter()
                .any(|message| message["method"] == "$/lean/rpc/release"
                    && message["params"]["refs"] == json!([{"p":"late"},{"p":"late"}]))
        );
        worker.on_interactive_diagnostics(
            RequestId::own(998),
            Err(ResponseError {
                code: -32901,
                message: "old worker stopped".into(),
            }),
            session.clone(),
        );
        assert_eq!(worker.session, Some(session));
        assert!(worker.stopped_uri.is_none());
        assert!(worker.error.is_none());
    }

    #[test]
    fn unsupported_rpc_falls_back_once_but_null_connect_is_an_error() {
        let fixture = Fixture::new("fallback");
        fixture.cursor("file:///A.lean", 2);
        let mut worker = Worker::new(&fixture.shared);
        worker.request_goals();
        let id = worker.connecting.clone().unwrap();
        worker.on_connected(
            id,
            "file:///A.lean".into(),
            Err(ResponseError {
                code: -32601,
                message: "missing".into(),
            }),
        );
        assert!(!worker.rpc_supported);
        assert_eq!(worker.outstanding.len(), 2);
        finish(&mut worker, "FALLBACK");
        worker.request_goals();
        assert!(worker.connecting.is_none());
        let connections = fixture
            .output
            .messages()
            .iter()
            .filter(|m| m["method"] == "$/lean/rpc/connect")
            .count();
        assert_eq!(connections, 1);
        let mut worker = Worker::new(&fixture.shared);
        worker.request_goals();
        let id = worker.connecting.clone().unwrap();
        worker.on_connected(id, "file:///A.lean".into(), Ok(Value::Null));
        assert!(worker.error.is_some());
        assert!(worker.rpc_supported);
    }

    #[test]
    fn reconnect_keepalive_worker_stop_and_edit_recovery() {
        let fixture = Fixture::new("session");
        fixture.open("file:///A.lean", 1);
        fixture.cursor("file:///A.lean", 2);
        let mut worker = Worker::new(&fixture.shared);
        worker.request_goals();
        let id = worker.connecting.clone().unwrap();
        worker.on_connected(id, "file:///A.lean".into(), Ok(json!({"sessionId":"123"})));
        assert_eq!(worker.outstanding.len(), 2);
        worker.keep_alive_at = Some(Instant::now());
        worker.on_timeout();
        assert!(
            fixture
                .output
                .messages()
                .iter()
                .any(|m| m["method"] == "$/lean/rpc/keepAlive")
        );
        let id = worker.outstanding[0].clone();
        worker.on_goal(
            &id,
            GoalKind::Tactic,
            Err(ResponseError {
                code: -32900,
                message: "reconnect".into(),
            }),
            worker.session.clone(),
        );
        assert!(worker.session.is_none());
        assert!(worker.request_at.is_some());
        worker.request_goals();
        assert!(worker.connecting.is_some());
        worker.failed(ResponseError {
            code: -32902,
            message: "worker crashed".into(),
        });
        worker.request_goals();
        assert!(worker.connecting.is_none());
        fixture.edit("file:///A.lean", 2);
        worker.on_event(Event::Changed {
            uri: "file:///A.lean".into(),
        });
        worker.request_goals();
        assert!(worker.connecting.is_some());
        let (tx, rx) = mpsc::channel();
        worker.on_event(Event::Stopped(tx));
        rx.try_recv().unwrap();
        assert!(worker.stopped);
        assert!(worker.last_written.contains("stopped"));
    }

    #[test]
    fn old_version_and_closed_document_diagnostics_are_discarded() {
        let fixture = Fixture::new("diagnostics");
        let uri = "file:///A.lean";
        fixture.open(uri, 1);
        fixture.cursor(uri, 2);
        let mut worker = fixture.plain_worker();
        let diag = Diagnostic::from_json(&json!({"message":"diagnostic", "severity":1,
            "range":{"start":{"line":1,"character":0},"end":{"line":1,"character":4}}}))
        .unwrap();
        fixture.edit(uri, 2);
        worker.on_event(Event::Diagnostics {
            uri: uri.into(),
            version: Some(1),
            diagnostics: vec![diag.clone()],
        });
        assert!(!worker.diagnostics.contains_key(uri));
        worker.on_event(Event::Diagnostics {
            uri: uri.into(),
            version: Some(2),
            diagnostics: vec![diag.clone()],
        });
        assert!(worker.last_written.contains("diagnostic"));
        {
            let mut state = fixture.shared.state();
            state.documents.close(&json!({"textDocument":{"uri":uri}}));
            state.document_closed(uri);
        }
        worker.on_event(Event::Changed { uri: uri.into() });
        worker.on_event(Event::Diagnostics {
            uri: uri.into(),
            version: Some(2),
            diagnostics: vec![diag],
        });
        assert!(!worker.diagnostics.contains_key(uri));
        assert_eq!(worker.last_written, render::PLACEHOLDER);
    }

    #[test]
    fn failed_writes_retry_identical_content_after_path_recovers() {
        let fixture = Fixture::new("write-retry");
        let path = &fixture.shared.config.goals_file;
        let _ = std::fs::remove_file(path);
        std::fs::create_dir(path).unwrap();
        let mut worker = fixture.plain_worker();
        worker.write();
        assert!(worker.last_written.is_empty());
        assert!(worker.write_at.is_some());
        std::fs::remove_dir(path).unwrap();
        worker.write();
        assert_eq!(std::fs::read_to_string(path).unwrap(), render::PLACEHOLDER);
        assert!(worker.write_at.is_none());
    }

    #[test]
    fn late_rpc_result_is_released_without_overwriting_current_snapshot() {
        let fixture = Fixture::new("late-refs");
        fixture.cursor("file:///A.lean", 2);
        let mut worker = fixture.plain_worker();
        worker.request_goals();
        finish(&mut worker, "CURRENT");
        worker.on_goal(
            &RequestId::own(999),
            GoalKind::Tactic,
            Ok(json!({"old":{"p":"1"}})),
            Some(Session {
                uri: "file:///A.lean".into(),
                id: "123".into(),
            }),
        );
        assert!(worker.last_written.contains("CURRENT"));
        let messages = fixture.output.messages();
        let release = messages
            .iter()
            .find(|m| m["method"] == "$/lean/rpc/release")
            .unwrap();
        assert_eq!(release["params"]["refs"], json!([{"p":"1"}]));
        assert!(matches!(&worker.shown.tactic, Some(TacticGoals::Plain(_))));
    }
}
