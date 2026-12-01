//! In-process InfoView frontend channel. The UI never reads the LSP stream or
//! waits for Lean on its event loop; snapshots and interaction replies arrive
//! independently. JSON pointers address RPC references in the current snapshot
//! or in an earlier interaction result.

use crate::lsp::{RequestId, ResponseError, ResponseResult};
use crate::rpc::{References, Session};
use crate::shared::{Event, GoalTarget, Pending, Shared};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MAX_TICKETS: usize = 32;
const MAX_PENDING: usize = 16;
const MAX_RESULTS: usize = 32;
const RPC_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: u64,
    pub data: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "camelCase")]
pub enum Source {
    Snapshot { id: u64 },
    Result { handle: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoToKind {
    Declaration,
    Definition,
    Type,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum Action {
    Inspect {
        source: Source,
        path: String,
    },
    Navigate {
        source: Source,
        path: String,
        kind: GoToKind,
    },
    ExpandTrace {
        source: Source,
        path: String,
    },
    Release {
        handle: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "camelCase")]
pub enum Reply {
    Rpc { handle: u64, value: Value },
    Released,
}

pub type Response = Result<Reply, ResponseError>;

/// Own the backend on the thread running `run_with_view`; keep the cloneable
/// client in the frontend. There is no socket, runtime, or extra LSP connection.
pub fn channel() -> (ViewClient, ViewBackend) {
    let (events, receiver) = mpsc::channel();
    let hub = Arc::new(Hub::default());
    (
        ViewClient {
            events: events.clone(),
            hub: hub.clone(),
        },
        ViewBackend {
            events,
            receiver,
            hub,
            enabled: true,
        },
    )
}

pub struct ViewBackend {
    pub(crate) events: Sender<Event>,
    pub(crate) receiver: Receiver<Event>,
    pub(crate) hub: Arc<Hub>,
    pub(crate) enabled: bool,
}

#[derive(Clone)]
pub struct ViewClient {
    events: Sender<Event>,
    hub: Arc<Hub>,
}

impl ViewClient {
    /// The most recent immutable snapshot, or `None` before the first update.
    pub fn latest(&self) -> Option<Arc<Snapshot>> {
        self.hub.latest()
    }

    /// Coalesced notifications: read `latest()` after each wakeup. An initial
    /// wakeup is queued so subscribing cannot miss an already-published state.
    pub fn subscribe(&self) -> Receiver<()> {
        self.hub.subscribe()
    }

    /// Queue an interaction without blocking the UI. At most 32 unconsumed
    /// tickets may exist; Lean itself receives at most 16 concurrent calls.
    pub fn request(&self, action: Action) -> Ticket {
        let (reply, receiver) = mpsc::channel();
        let id = self.hub.next_request.fetch_add(1, Ordering::Relaxed);
        let accepted = {
            let mut state = self.hub.state();
            if let Some(error) = &state.closed {
                Err(error.clone())
            } else if state.active.len() >= MAX_TICKETS {
                Err(error(-32803, "Too many outstanding InfoView requests"))
            } else {
                state.active.insert(id, reply.clone());
                Ok(())
            }
        };
        let completed = match accepted {
            Err(error) => {
                let _ = reply.send(Err(error));
                true
            }
            Ok(()) => match self.events.send(Event::ViewRequest { id, action, reply }) {
                Ok(()) => false,
                Err(failed) => {
                    self.hub.finish(id);
                    if let Event::ViewRequest { reply, .. } = failed.0 {
                        let _ = reply.send(Err(error(-32901, "InfoView backend stopped")));
                    }
                    true
                }
            },
        };
        Ticket {
            id,
            receiver,
            completed,
            events: self.events.clone(),
            hub: self.hub.clone(),
        }
    }
}

/// Dropping an unread ticket cancels its call or releases its completed result.
/// A received `Reply::Rpc` remains valid until explicitly released, its source
/// goals/messages change, or it is evicted when the 32-result FIFO is full.
pub struct Ticket {
    id: u64,
    receiver: Receiver<Response>,
    completed: bool,
    events: Sender<Event>,
    hub: Arc<Hub>,
}

impl Ticket {
    pub fn try_recv(&mut self) -> Result<Response, mpsc::TryRecvError> {
        let response = self.receiver.try_recv()?;
        self.complete();
        Ok(response)
    }

    /// Intended for worker threads and tests; UI code should use `try_recv`.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Response, mpsc::RecvTimeoutError> {
        let response = self.receiver.recv_timeout(timeout)?;
        self.complete();
        Ok(response)
    }

    fn complete(&mut self) {
        self.completed = true;
        self.hub.finish(self.id);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.completed && self.events.send(Event::CancelView(self.id)).is_err() {
            self.hub.finish(self.id);
        }
    }
}

#[derive(Default)]
struct HubState {
    latest: Option<Arc<Snapshot>>,
    subscribers: Vec<SyncSender<()>>,
    closed: Option<ResponseError>,
    active: HashMap<u64, Sender<Response>>,
}

pub(crate) struct Hub {
    state: Mutex<HubState>,
    next_request: AtomicU64,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            next_request: AtomicU64::new(1),
        }
    }
}

impl Hub {
    fn state(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn publish(&self, data: Value) -> Arc<Snapshot> {
        let mut state = self.state();
        if let Some(snapshot) = &state.latest
            && snapshot.data == data
        {
            return snapshot.clone();
        }
        let id = state.latest.as_ref().map_or(1, |snapshot| snapshot.id + 1);
        let snapshot = Arc::new(Snapshot { id, data });
        state.latest = Some(snapshot.clone());
        wake(&mut state);
        snapshot
    }

    pub(crate) fn latest(&self) -> Option<Arc<Snapshot>> {
        self.state().latest.clone()
    }

    fn subscribe(&self) -> Receiver<()> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut state = self.state();
        let _ = sender.try_send(());
        state.subscribers.push(sender);
        receiver
    }

    pub(crate) fn close(&self, error: ResponseError) {
        let mut state = self.state();
        if state.closed.is_none() {
            state.closed = Some(error);
        }
        let error = state.closed.as_ref().unwrap().clone();
        for (_, reply) in state.active.drain() {
            let _ = reply.send(Err(error.clone()));
        }
        wake(&mut state);
    }

    fn finish(&self, id: u64) {
        self.state().active.remove(&id);
    }
}

fn wake(state: &mut HubState) {
    state
        .subscribers
        .retain(|subscriber| match subscriber.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => true,
            Err(TrySendError::Disconnected(())) => false,
        });
}

struct PendingView {
    view_id: u64,
    reply: Sender<Response>,
    deadline: Instant,
    session: Session,
    parent_handle: Option<u64>,
}

struct Held {
    view_id: u64,
    value: Value,
    refs: References,
}

pub(crate) struct Controller {
    hub: Arc<Hub>,
    target: Option<GoalTarget>,
    session: Option<Session>,
    snapshot: Option<Arc<Snapshot>>,
    pending: HashMap<RequestId, PendingView>,
    request_ids: HashMap<u64, RequestId>,
    results: BTreeMap<u64, Held>,
    completed: HashMap<u64, u64>,
    next_handle: u64,
}

impl Controller {
    pub(crate) fn new(hub: Arc<Hub>) -> Self {
        Self {
            hub,
            target: None,
            session: None,
            snapshot: None,
            pending: HashMap::new(),
            request_ids: HashMap::new(),
            results: BTreeMap::new(),
            completed: HashMap::new(),
            next_handle: 1,
        }
    }

    pub(crate) fn sync(
        &mut self,
        shared: &Shared,
        target: Option<GoalTarget>,
        session: Option<Session>,
        snapshot: Arc<Snapshot>,
    ) {
        let source_changed = self.snapshot.as_ref().is_none_or(|previous| {
            previous.data.get("goals") != snapshot.data.get("goals")
                || previous.data.get("interactiveDiagnostics")
                    != snapshot.data.get("interactiveDiagnostics")
        });
        if !same_target(&self.target, &target) || self.session != session || source_changed {
            self.clear(shared, true, error(-32801, "InfoView snapshot changed"));
        }
        self.target = target;
        self.session = session;
        self.snapshot = Some(snapshot);
    }

    pub(crate) fn request(
        &mut self,
        shared: &Shared,
        id: u64,
        action: Action,
        reply: Sender<Response>,
    ) {
        if let Action::Release { handle } = action {
            let response = if self.release_result(shared, handle) {
                Ok(Reply::Released)
            } else {
                Err(error(-32801, "InfoView result has expired"))
            };
            if reply.send(response).is_err() {
                self.hub.finish(id);
            }
            return;
        }
        let prepared = self.prepare(shared, &action);
        let (method, params, parent_handle) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                if reply.send(Err(error)).is_err() {
                    self.hub.finish(id);
                }
                return;
            }
        };
        if self.pending.len() >= MAX_PENDING {
            if reply
                .send(Err(error(-32803, "Too many pending InfoView calls")))
                .is_err()
            {
                self.hub.finish(id);
            }
            return;
        }
        let session = self.session.as_ref().unwrap().clone();
        let target = self.target.as_ref().unwrap();
        let request = shared.request_server(
            "$/lean/rpc/call",
            session.call_with(&target.cursor, method, params),
            Pending::RpcView(session.clone()),
        );
        self.request_ids.insert(id, request.clone());
        self.pending.insert(
            request,
            PendingView {
                view_id: id,
                reply,
                deadline: Instant::now() + RPC_TIMEOUT,
                session,
                parent_handle,
            },
        );
    }

    fn prepare(
        &self,
        shared: &Shared,
        action: &Action,
    ) -> Result<(&'static str, Value, Option<u64>), ResponseError> {
        let snapshot = self
            .snapshot
            .as_ref()
            .ok_or_else(|| error(-32801, "No InfoView snapshot is available"))?;
        if self.target.is_none()
            || self.session.is_none()
            || !same_target(&self.target, &shared.goal_target())
            || snapshot.data.get("stale").and_then(Value::as_bool) == Some(true)
            || snapshot
                .data
                .get("error")
                .is_some_and(|value| !value.is_null())
        {
            return Err(error(-32801, "InfoView snapshot is unavailable or stale"));
        }
        let (source, path) = match action {
            Action::Inspect { source, path }
            | Action::Navigate { source, path, .. }
            | Action::ExpandTrace { source, path } => (source, path),
            Action::Release { .. } => unreachable!(),
        };
        let (value, parent_handle) = match source {
            Source::Snapshot { id } if *id == snapshot.id => (&snapshot.data, None),
            Source::Result { handle } => {
                let held = self
                    .results
                    .get(handle)
                    .ok_or_else(|| error(-32801, "InfoView result has expired"))?;
                (&held.value, Some(*handle))
            }
            Source::Snapshot { .. } => return Err(error(-32801, "InfoView snapshot has expired")),
        };
        let pointer = value
            .pointer(path)
            .filter(|value| is_rpc_pointer(value))
            .ok_or_else(|| error(-32602, "Path must address a Lean RPC reference"))?
            .clone();
        Ok(match action {
            Action::Inspect { .. } => (
                "Lean.Widget.InteractiveDiagnostics.infoToInteractive",
                pointer,
                parent_handle,
            ),
            Action::Navigate { kind, .. } => (
                "Lean.Widget.getGoToLocation",
                json!({"kind":kind, "info":pointer}),
                parent_handle,
            ),
            Action::ExpandTrace { .. } => (
                "Lean.Widget.lazyTraceChildrenToInteractive",
                pointer,
                parent_handle,
            ),
            Action::Release { .. } => unreachable!(),
        })
    }

    pub(crate) fn cancel(&mut self, shared: &Shared, id: u64) {
        if let Some(request) = self.request_ids.get(&id).cloned() {
            self.cancel_pending(
                shared,
                &request,
                true,
                error(-32800, "InfoView request cancelled"),
            );
        } else if let Some(handle) = self.completed.get(&id).copied() {
            self.release_result(shared, handle);
        }
        // Drop keeps this permit until cancellation is consumed, bounding the
        // event queue even if a frontend repeatedly creates and drops tickets.
        self.hub.finish(id);
    }

    pub(crate) fn arrive(
        &mut self,
        shared: &Shared,
        id: RequestId,
        result: ResponseResult,
        session: Session,
    ) -> bool {
        let refs = result
            .as_ref()
            .ok()
            .map(|value| References::new(session.clone(), value));
        let Some(pending) = self.pending.remove(&id) else {
            if let Some(refs) = refs {
                refs.release(shared);
            }
            return false;
        };
        self.request_ids.remove(&pending.view_id);
        if pending.session != session || self.session.as_ref() != Some(&session) {
            if let Some(refs) = refs {
                refs.release(shared);
            }
            if pending
                .reply
                .send(Err(error(-32801, "Lean RPC session changed")))
                .is_err()
            {
                self.hub.finish(pending.view_id);
            }
            return false;
        }
        match result {
            Err(error) => {
                if pending.reply.send(Err(error)).is_err() {
                    self.hub.finish(pending.view_id);
                }
            }
            Ok(value) => {
                while self.results.len() >= MAX_RESULTS {
                    let oldest = *self.results.first_key_value().unwrap().0;
                    self.release_result(shared, oldest);
                }
                let handle = self.next_handle;
                self.next_handle += 1;
                self.results.insert(
                    handle,
                    Held {
                        view_id: pending.view_id,
                        value: value.clone(),
                        refs: refs.unwrap(),
                    },
                );
                self.completed.insert(pending.view_id, handle);
                if pending
                    .reply
                    .send(Ok(Reply::Rpc { handle, value }))
                    .is_err()
                {
                    self.release_result(shared, handle);
                    self.hub.finish(pending.view_id);
                }
            }
        }
        true
    }

    fn cancel_pending(
        &mut self,
        shared: &Shared,
        id: &RequestId,
        server_alive: bool,
        error: ResponseError,
    ) {
        let Some(pending) = self.pending.remove(id) else {
            return;
        };
        self.request_ids.remove(&pending.view_id);
        if server_alive {
            shared.cancel_server([id.clone()]);
        } else {
            shared.state().pending.remove(id);
        }
        if pending.reply.send(Err(error)).is_err() {
            self.hub.finish(pending.view_id);
        }
    }

    fn release_result(&mut self, shared: &Shared, handle: u64) -> bool {
        let Some(held) = self.results.remove(&handle) else {
            return false;
        };
        self.completed.remove(&held.view_id);
        let dependent: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.parent_handle == Some(handle))
            .map(|(id, _)| id.clone())
            .collect();
        for id in dependent {
            self.cancel_pending(
                shared,
                &id,
                true,
                error(-32801, "Parent InfoView result was released"),
            );
        }
        held.refs.release(shared);
        true
    }

    pub(crate) fn tick(&mut self, shared: &Shared) {
        let now = Instant::now();
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.cancel_pending(
                shared,
                &id,
                true,
                error(-32803, "Lean InfoView request timed out"),
            );
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending.values().map(|pending| pending.deadline).min()
    }

    fn clear(&mut self, shared: &Shared, server_alive: bool, error: ResponseError) {
        let ids: Vec<_> = self.pending.keys().cloned().collect();
        for id in ids {
            self.cancel_pending(shared, &id, server_alive, error.clone());
        }
        for (_, held) in std::mem::take(&mut self.results) {
            if server_alive {
                held.refs.release(shared);
            }
        }
        self.completed.clear();
    }

    pub(crate) fn stop(&mut self, shared: &Shared, server_alive: bool) {
        self.clear(
            shared,
            server_alive,
            error(
                if server_alive { -32801 } else { -32901 },
                if server_alive {
                    "InfoView snapshot changed"
                } else {
                    "Lean language server stopped"
                },
            ),
        );
        self.target = None;
        self.session = None;
        self.snapshot = None;
    }
}

fn error(code: i64, message: impl Into<String>) -> ResponseError {
    ResponseError {
        code,
        message: message.into(),
    }
}

fn same_target(left: &Option<GoalTarget>, right: &Option<GoalTarget>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.cursor == right.cursor && left.version == right.version,
        (None, None) => true,
        _ => false,
    }
}

fn is_rpc_pointer(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == 1
            && ["p", "__rpcref"]
                .iter()
                .any(|key| object.get(*key).is_some_and(Value::is_string))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakeups_are_coalesced_and_identical_snapshots_keep_identity() {
        let (client, backend) = channel();
        let wakeups = client.subscribe();
        assert!(client.latest().is_none());
        let first = backend.hub.publish(json!({"goals": []}));
        let same = backend.hub.publish(json!({"goals": []}));
        assert!(Arc::ptr_eq(&first, &same));
        let next = backend.hub.publish(json!({"goals": [1]}));
        assert!(next.id > first.id);
        wakeups.try_recv().unwrap();
        assert_eq!(wakeups.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(client.latest().unwrap().id, next.id);
    }

    #[test]
    fn dropping_queued_tickets_cannot_bypass_the_outstanding_bound() {
        let (client, backend) = channel();
        for _ in 0..MAX_TICKETS {
            drop(client.request(Action::Release { handle: 1 }));
        }
        let mut rejected = client.request(Action::Release { handle: 1 });
        assert_eq!(rejected.try_recv().unwrap().unwrap_err().code, -32803);
        assert_eq!(backend.receiver.try_iter().count(), 2 * MAX_TICKETS);
    }

    #[test]
    fn closed_backend_returns_its_error_without_enqueuing_requests() {
        let (client, backend) = channel();
        backend.hub.close(error(-32803, "InfoView is disabled"));
        backend.hub.close(error(-32901, "stopped"));
        let mut ticket = client.request(Action::Release { handle: 1 });
        assert_eq!(ticket.try_recv().unwrap().unwrap_err().code, -32803);
        drop(ticket);
        assert!(backend.receiver.try_recv().is_err());
    }

    #[test]
    fn closing_completes_tickets_queued_before_backend_startup() {
        let (client, backend) = channel();
        let mut ticket = client.request(Action::Release { handle: 1 });
        assert!(matches!(ticket.try_recv(), Err(mpsc::TryRecvError::Empty)));
        backend.hub.close(error(-32803, "InfoView is disabled"));
        assert_eq!(
            ticket
                .recv_timeout(Duration::from_millis(100))
                .unwrap()
                .unwrap_err()
                .code,
            -32803
        );
        assert!(backend.hub.state().active.is_empty());
    }

    fn controller() -> (Shared, Controller, Arc<Snapshot>) {
        let hub = Arc::new(Hub::default());
        let (events, _) = mpsc::channel();
        let (hover, _) = mpsc::channel();
        let mut shared = Shared::new(
            crate::Config::new(std::env::temp_dir().join("view-unit.md")),
            std::io::sink(),
            std::io::sink(),
            events,
            hover,
        );
        shared.view = hub.clone();
        shared.state().set_cursor(Some(crate::lsp::Cursor {
            uri: "file:///View.lean".into(),
            pos: crate::lsp::Position {
                line: 0,
                character: 0,
            },
        }));
        let snapshot = hub.publish(json!({"info":{"p":"goal"}, "stale":false, "error":null}));
        let mut controller = Controller::new(hub);
        controller.sync(
            &shared,
            shared.goal_target(),
            Some(Session {
                uri: "file:///View.lean".into(),
                id: "1".into(),
            }),
            snapshot.clone(),
        );
        (shared, controller, snapshot)
    }

    #[test]
    fn dropping_an_unread_completed_reply_releases_its_result() {
        let (shared, mut controller, snapshot) = controller();
        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            1,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        let request = controller.request_ids[&1].clone();
        controller.arrive(
            &shared,
            request,
            Ok(json!({"type":{"p":"popup"}})),
            controller.session.as_ref().unwrap().clone(),
        );
        assert_eq!(controller.results.len(), 1);
        drop(receiver);
        controller.cancel(&shared, 1);
        assert!(controller.results.is_empty());
        assert!(controller.completed.is_empty());
    }

    #[test]
    fn releasing_a_result_cancels_calls_using_its_references() {
        let (shared, mut controller, snapshot) = controller();
        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            1,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        let request = controller.request_ids[&1].clone();
        controller.arrive(
            &shared,
            request,
            Ok(json!({"info":{"p":"popup"}})),
            controller.session.as_ref().unwrap().clone(),
        );
        let Reply::Rpc { handle, .. } = receiver.recv().unwrap().unwrap() else {
            panic!()
        };
        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            2,
            Action::Inspect {
                source: Source::Result { handle },
                path: "/info".into(),
            },
            reply,
        );
        assert_eq!(controller.pending.len(), 1);
        assert!(controller.release_result(&shared, handle));
        assert!(controller.pending.is_empty());
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, -32801);
    }

    #[test]
    fn progress_updates_preserve_results_but_goal_changes_invalidate_them() {
        let (shared, mut controller, snapshot) = controller();
        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            1,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        let request = controller.request_ids[&1].clone();
        controller.arrive(
            &shared,
            request,
            Ok(json!({"info":{"p":"popup"}})),
            controller.session.as_ref().unwrap().clone(),
        );
        let Reply::Rpc { handle, .. } = receiver.recv().unwrap().unwrap() else {
            panic!()
        };

        let mut progress = snapshot.data.clone();
        progress["elaborating"] = json!(12);
        let next = shared.view.publish(progress);
        controller.sync(
            &shared,
            shared.goal_target(),
            controller.session.clone(),
            next.clone(),
        );
        assert!(controller.results.contains_key(&handle));
        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            2,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, -32801);

        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            3,
            Action::Inspect {
                source: Source::Result { handle },
                path: "/info".into(),
            },
            reply,
        );
        assert_eq!(controller.pending.len(), 1);
        let mut changed = next.data.clone();
        changed["goals"] = json!({"tactic":{"goals":[]}});
        let next = shared.view.publish(changed);
        controller.sync(
            &shared,
            shared.goal_target(),
            controller.session.clone(),
            next,
        );
        assert!(controller.results.is_empty());
        assert!(controller.pending.is_empty());
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, -32801);
    }

    #[test]
    fn cancelled_or_old_session_errors_do_not_fail_the_current_view() {
        let (shared, mut controller, snapshot) = controller();
        let session = controller.session.clone().unwrap();
        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            1,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        let request = controller.request_ids[&1].clone();
        controller.cancel(&shared, 1);
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, -32800);
        assert!(!controller.arrive(
            &shared,
            request,
            Err(error(-32901, "Old file worker stopped")),
            session.clone()
        ));

        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            2,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        let request = controller.request_ids[&2].clone();
        let replacement = Session {
            uri: session.uri.clone(),
            id: "replacement".into(),
        };
        controller.sync(
            &shared,
            shared.goal_target(),
            Some(replacement),
            snapshot.clone(),
        );
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, -32801);
        assert!(!controller.arrive(
            &shared,
            request,
            Err(error(-32900, "Old session expired")),
            session
        ));

        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            3,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        let request = controller.request_ids[&3].clone();
        assert!(controller.arrive(
            &shared,
            request,
            Err(error(-32900, "Current session expired")),
            controller.session.clone().unwrap()
        ));
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, -32900);
    }

    #[test]
    fn expired_calls_leave_only_late_response_routing() {
        let (shared, mut controller, snapshot) = controller();
        let (reply, receiver) = mpsc::channel();
        controller.request(
            &shared,
            1,
            Action::Inspect {
                source: Source::Snapshot { id: snapshot.id },
                path: "/info".into(),
            },
            reply,
        );
        let request = controller.request_ids[&1].clone();
        controller.pending.get_mut(&request).unwrap().deadline = Instant::now();
        controller.tick(&shared);
        assert!(controller.pending.is_empty());
        assert!(controller.request_ids.is_empty());
        assert!(controller.deadline().is_none());
        assert_eq!(receiver.recv().unwrap().unwrap_err().code, -32803);
        assert!(matches!(
            shared.state().pending.get(&request),
            Some(Pending::DiscardRpc(_))
        ));
        assert!(!controller.arrive(
            &shared,
            request,
            Ok(json!({"info":{"p":"late"}})),
            controller.session.clone().unwrap()
        ));
        assert!(controller.results.is_empty());
    }
}
