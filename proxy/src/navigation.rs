//! Bounded, asynchronous definition prefetch for Markdown's ordinary links.
//!
//! Markdown cannot request a definition when a rendered expression is clicked.
//! Resolve a small set from the displayed expressions instead, after the source
//! settles. Source RPC references remain owned by the goals/messages worker;
//! clear this resolver before releasing those source leases.

use crate::infoview::LocationLink;
use crate::lsp::{RequestId, ResponseResult};
use crate::rpc::{References, Session};
use crate::shared::{GoalTarget, Pending, Shared};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

pub const MAX_REFERENCES: usize = 32;
const MAX_PENDING: usize = 4;
const MAX_LOCATIONS: usize = 8;
const SETTLE: Duration = Duration::from_millis(250);
const TIMEOUT: Duration = Duration::from_secs(15);

/// Completed lookups. An empty list is a cached missing/failed definition.
pub type Definitions = HashMap<String, Vec<LocationLink>>;

/// Keep the wire format in the identity; arbitrary `info`, context, or trace
/// objects must not accidentally be submitted as an expression reference.
pub fn reference_key(reference: &Value) -> Option<String> {
    let object = reference.as_object()?;
    if object.len() != 1 {
        return None;
    }
    for name in ["p", "__rpcref"] {
        if let Some(id) = object.get(name).and_then(Value::as_str) {
            return Some(format!("{name}:{id}"));
        }
    }
    None
}

struct Lookup {
    key: String,
    session: Session,
    deadline: Instant,
}

#[derive(Default)]
pub struct Resolver {
    target: Option<GoalTarget>,
    session: Option<Session>,
    seen: HashSet<String>,
    queue: VecDeque<(String, Value)>,
    pending: HashMap<RequestId, Lookup>,
    definitions: Definitions,
    ready_at: Option<Instant>,
    /// Missing optional navigation support is remembered across source updates
    /// within a session, but never carried into a replacement Lean session.
    disabled_session: Option<Session>,
}

impl Resolver {
    /// Add expressions from another displayed part of the same source snapshot.
    /// Duplicates and negative results do not consume another query. Updating
    /// status or progress must not restart this settling delay.
    pub fn update(
        &mut self,
        shared: &Shared,
        target: &GoalTarget,
        session: &Session,
        references: Vec<Value>,
    ) {
        if self.target.as_ref() != Some(target) || self.session.as_ref() != Some(session) {
            self.clear(shared);
            self.target = Some(target.clone());
            self.session = Some(session.clone());
        }
        if self
            .disabled_session
            .as_ref()
            .is_some_and(|disabled| disabled != session)
        {
            self.disabled_session = None;
        }
        if self.disabled_session.as_ref() == Some(session) {
            return;
        }
        if session.uri != target.cursor.uri {
            return;
        }
        let was_empty = self.queue.is_empty();
        for reference in references {
            if self.seen.len() >= MAX_REFERENCES {
                break;
            }
            let Some(key) = reference_key(&reference) else {
                continue;
            };
            if self.seen.insert(key.clone()) {
                self.queue.push_back((key, reference));
            }
        }
        if was_empty && !self.queue.is_empty() && self.ready_at.is_none() {
            self.ready_at = Some(Instant::now() + SETTLE);
        }
    }

    pub fn definitions(&self) -> &Definitions {
        &self.definitions
    }

    /// Issue at most four simultaneous requests. Starting a replacement source
    /// must go through `update` after its old references have been invalidated.
    pub fn pump(&mut self, shared: &Shared) {
        if self.target != shared.goal_target() {
            self.clear(shared);
            return;
        }
        if self.ready_at.is_some_and(|at| at > Instant::now()) {
            return;
        }
        let (Some(target), Some(session)) = (&self.target, &self.session) else {
            return;
        };
        while self.pending.len() < MAX_PENDING {
            let Some((key, reference)) = self.queue.pop_front() else {
                self.ready_at = None;
                break;
            };
            let id = shared.request_server(
                "$/lean/rpc/call",
                session.call_with(
                    &target.cursor,
                    "Lean.Widget.getGoToLocation",
                    json!({"kind": "definition", "info": reference}),
                ),
                Pending::RpcNavigation(session.clone()),
            );
            self.pending.insert(
                id,
                Lookup {
                    key,
                    session: session.clone(),
                    deadline: Instant::now() + TIMEOUT,
                },
            );
        }
        if self.queue.is_empty() {
            self.ready_at = None;
        }
    }

    /// Never return an already elapsed queue deadline while all slots are busy:
    /// the worker should sleep until a response or one of the RPC deadlines.
    pub fn deadline(&self) -> Option<Instant> {
        let queue = (self.pending.len() < MAX_PENDING && !self.queue.is_empty())
            .then_some(self.ready_at)
            .flatten();
        self.pending
            .values()
            .map(|lookup| lookup.deadline)
            .chain(queue)
            .min()
    }

    /// Returns whether timed-out queries have completed with a negative result.
    pub fn tick(&mut self, shared: &Shared) -> bool {
        let now = Instant::now();
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, lookup)| lookup.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        let changed = !expired.is_empty();
        for id in &expired {
            if let Some(lookup) = self.pending.remove(id) {
                self.definitions.insert(lookup.key, Vec::new());
            }
        }
        shared.cancel_server(expired);
        self.pump(shared);
        changed
    }

    /// Every success may own RPC references even if malformed or no longer
    /// relevant. Navigation caches only copied source locations, never leases.
    /// Returns whether this is an accepted response for the current source.
    pub fn arrive(
        &mut self,
        shared: &Shared,
        id: RequestId,
        result: ResponseResult,
        session: Session,
    ) -> bool {
        if let Ok(value) = &result {
            References::new(session.clone(), value).release(shared);
        }
        let Some(lookup) = self.pending.remove(&id) else {
            return false;
        };
        if self.target != shared.goal_target()
            || self.session.as_ref() != Some(&session)
            || lookup.session != session
        {
            self.pump(shared);
            return false;
        }
        let unsupported = result
            .as_ref()
            .err()
            .is_some_and(|error| error.unsupported());
        let fatal = result
            .as_ref()
            .err()
            .is_some_and(|error| error.reconnect() || error.stopped());
        let locations = match result {
            Ok(Value::Array(locations)) => locations
                .into_iter()
                .take(MAX_LOCATIONS)
                .map(serde_json::from_value::<LocationLink>)
                .collect::<Result<Vec<_>, _>>()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        self.definitions.insert(lookup.key, locations);
        if unsupported {
            self.disabled_session = Some(session);
            let pending = std::mem::take(&mut self.pending);
            let ids: Vec<_> = pending.keys().cloned().collect();
            for (_, lookup) in pending {
                self.definitions.insert(lookup.key, Vec::new());
            }
            for (key, _) in self.queue.drain(..) {
                self.definitions.insert(key, Vec::new());
            }
            self.ready_at = None;
            shared.cancel_server(ids);
        } else if !fatal {
            self.pump(shared);
        }
        true
    }

    /// Cancel before the worker drops the source references. Keep cancelled
    /// response routing so late returned references can still be released.
    pub fn clear(&mut self, shared: &Shared) {
        shared.cancel_server(self.pending.keys().cloned().collect::<Vec<_>>());
        let disabled = self.disabled_session.take();
        self.stop();
        self.disabled_session = disabled;
    }

    /// A closed Lean stream owns cleanup; do not write cancellation to it.
    pub fn stop(&mut self) {
        self.pending.clear();
        self.queue.clear();
        self.seen.clear();
        self.definitions.clear();
        self.ready_at = None;
        self.target = None;
        self.session = None;
        self.disabled_session = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing;
    use crate::lsp::{Cursor, Position, ResponseError};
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
            let mut input = io::Cursor::new(self.0.lock().unwrap().clone());
            let mut messages = Vec::new();
            while let Some(message) = framing::read_message(&mut input).unwrap() {
                messages.push(message.value());
            }
            messages
        }
    }

    struct Fixture {
        shared: Shared,
        output: Output,
        target: GoalTarget,
        session: Session,
    }

    impl Fixture {
        fn new() -> Self {
            let output = Output::default();
            let shared = Shared::new(
                crate::Config::new("navigation-test.md".into()),
                io::sink(),
                output.clone(),
                mpsc::channel().0,
                mpsc::channel().0,
            );
            shared.state().set_cursor(Some(Cursor {
                uri: "file:///Navigation.lean".into(),
                pos: Position {
                    line: 3,
                    character: 2,
                },
            }));
            let target = shared.goal_target().unwrap();
            let session = Session {
                uri: target.cursor.uri.clone(),
                id: "session".into(),
            };
            Self {
                shared,
                output,
                target,
                session,
            }
        }

        fn update(&self, resolver: &mut Resolver, refs: Vec<Value>) {
            resolver.update(&self.shared, &self.target, &self.session, refs);
        }

        fn start(&self, resolver: &mut Resolver) {
            resolver.ready_at = Some(Instant::now());
            resolver.pump(&self.shared);
        }

        fn answer(&self, resolver: &mut Resolver, id: RequestId, result: ResponseResult) -> bool {
            // The server router consumes its slot before delivering the event.
            self.shared.state().pending.remove(&id);
            resolver.arrive(&self.shared, id, result, self.session.clone())
        }
    }

    fn location(line: u64) -> Value {
        json!({"targetUri":"file:///Definition.lean", "targetRange": {
            "start":{"line":line,"character":0},"end":{"line":line,"character":10}},
            "targetSelectionRange":{"start":{"line":line,"character":2},
                "end":{"line":line,"character":5}}})
    }

    #[test]
    fn reference_keys_accept_only_exact_rpc_pointers() {
        assert_eq!(reference_key(&json!({"p":"1"})), Some("p:1".into()));
        assert_eq!(
            reference_key(&json!({"__rpcref":"1"})),
            Some("__rpcref:1".into())
        );
        for invalid in [
            json!({"p":1}),
            json!({"p":"1","text":"x"}),
            json!({"info":{"p":"1"}}),
            json!(null),
        ] {
            assert!(reference_key(&invalid).is_none());
        }
    }

    #[test]
    fn settling_deduplication_and_concurrency_are_bounded() {
        let fixture = Fixture::new();
        let mut resolver = Resolver::default();
        let mut refs: Vec<_> = (0..100).map(|n| json!({"p":n.to_string()})).collect();
        refs.insert(1, refs[0].clone());
        fixture.update(&mut resolver, refs);
        fixture.update(&mut resolver, vec![json!({"p":"0"})]);
        assert_eq!(resolver.seen.len(), MAX_REFERENCES);
        resolver.pump(&fixture.shared);
        assert!(fixture.output.messages().is_empty());
        assert!(resolver.deadline().unwrap() > Instant::now());
        fixture.start(&mut resolver);
        assert_eq!(resolver.pending.len(), MAX_PENDING);
        assert_eq!(resolver.queue.len(), MAX_REFERENCES - MAX_PENDING);
        assert!(resolver.deadline().unwrap() > Instant::now());
        let messages = fixture.output.messages();
        assert_eq!(messages.len(), MAX_PENDING);
        assert_eq!(
            messages[0]["params"]["method"],
            "Lean.Widget.getGoToLocation"
        );
        assert_eq!(
            messages[0]["params"]["params"],
            json!({"kind":"definition","info":{"p":"0"}})
        );
        let id = resolver.pending.keys().next().unwrap().clone();
        assert!(fixture.answer(&mut resolver, id, Ok(json!([]))));
        assert_eq!(resolver.pending.len(), MAX_PENDING);
        assert_eq!(fixture.output.messages().len(), MAX_PENDING + 1);
    }

    #[test]
    fn successful_missing_malformed_and_failed_lookups_are_cached_once() {
        let fixture = Fixture::new();
        let mut resolver = Resolver::default();
        fixture.update(
            &mut resolver,
            (0..4).map(|n| json!({"p":n.to_string()})).collect(),
        );
        fixture.start(&mut resolver);
        let requests: Vec<_> = resolver
            .pending
            .iter()
            .map(|(id, lookup)| (id.clone(), lookup.key.clone()))
            .collect();
        for (index, (id, key)) in requests.iter().enumerate() {
            let result = match index {
                0 => Ok(json!([location(7)])),
                1 => Ok(json!([])),
                2 => Ok(json!({"malformed":true})),
                _ => Err(ResponseError {
                    code: -32601,
                    message: "unsupported".into(),
                }),
            };
            assert!(fixture.answer(&mut resolver, id.clone(), result));
            assert_eq!(resolver.definitions()[key].len(), usize::from(index == 0));
        }
        fixture.update(
            &mut resolver,
            (0..4).map(|n| json!({"p":n.to_string()})).collect(),
        );
        fixture.start(&mut resolver);
        assert!(resolver.pending.is_empty());
        assert_eq!(fixture.output.messages().len(), 4);
    }

    #[test]
    fn clear_cancels_before_late_success_releases_duplicate_references() {
        let fixture = Fixture::new();
        let mut resolver = Resolver::default();
        fixture.update(&mut resolver, vec![json!({"p":"1"})]);
        fixture.start(&mut resolver);
        let id = resolver.pending.keys().next().unwrap().clone();
        resolver.clear(&fixture.shared);
        assert!(matches!(
            fixture.shared.state().pending.get(&id),
            Some(Pending::DiscardRpc(_))
        ));
        assert!(!fixture.answer(
            &mut resolver,
            id,
            Ok(json!({"refs":[{"p":"late"},{"p":"late"}]}))
        ));
        assert!(resolver.definitions().is_empty());
        let messages = fixture.output.messages();
        assert_eq!(messages[1]["method"], "$/cancelRequest");
        assert_eq!(messages[2]["method"], "$/lean/rpc/release");
        assert_eq!(
            messages[2]["params"]["refs"],
            json!([{"p":"late"},{"p":"late"}])
        );
    }

    #[test]
    fn timeout_is_negative_cached_and_frees_a_slot_for_queued_work() {
        let fixture = Fixture::new();
        let mut resolver = Resolver::default();
        fixture.update(
            &mut resolver,
            (0..5).map(|n| json!({"p":n.to_string()})).collect(),
        );
        fixture.start(&mut resolver);
        let id = resolver.pending.keys().next().unwrap().clone();
        let lookup = resolver.pending.get_mut(&id).unwrap();
        let key = lookup.key.clone();
        lookup.deadline = Instant::now();
        assert!(resolver.tick(&fixture.shared));
        assert!(resolver.definitions()[&key].is_empty());
        assert_eq!(resolver.pending.len(), MAX_PENDING);
        assert!(resolver.queue.is_empty());
        assert!(!resolver.tick(&fixture.shared));
        assert!(matches!(
            fixture.shared.state().pending.get(&id),
            Some(Pending::DiscardRpc(_))
        ));
    }

    #[test]
    fn source_change_rejects_old_results_and_stop_never_writes() {
        let fixture = Fixture::new();
        let mut resolver = Resolver::default();
        fixture.update(&mut resolver, vec![json!({"p":"1"})]);
        fixture.start(&mut resolver);
        let id = resolver.pending.keys().next().unwrap().clone();
        fixture.shared.state().set_cursor(None);
        assert!(!fixture.answer(&mut resolver, id, Ok(json!([location(7)]))));
        assert!(resolver.definitions().is_empty());
        assert!(resolver.target.is_none());
        let messages = fixture.output.messages().len();
        resolver.stop();
        assert_eq!(fixture.output.messages().len(), messages);
        assert!(resolver.deadline().is_none());
    }

    #[test]
    fn unsupported_navigation_is_disabled_until_the_session_changes() {
        let fixture = Fixture::new();
        let mut resolver = Resolver::default();
        fixture.update(
            &mut resolver,
            (0..10).map(|n| json!({"p":n.to_string()})).collect(),
        );
        fixture.start(&mut resolver);
        let id = resolver.pending.keys().next().unwrap().clone();
        assert!(fixture.answer(
            &mut resolver,
            id,
            Err(ResponseError {
                code: -32601,
                message: "Optional navigation method is unavailable".into(),
            })
        ));
        assert!(resolver.pending.is_empty());
        assert!(resolver.queue.is_empty());
        assert_eq!(resolver.definitions().len(), 10);
        let calls = || {
            fixture
                .output
                .messages()
                .iter()
                .filter(|message| message["method"] == "$/lean/rpc/call")
                .count()
        };
        assert_eq!(calls(), MAX_PENDING);
        resolver.clear(&fixture.shared);
        fixture.update(&mut resolver, vec![json!({"p":"new-source"})]);
        fixture.start(&mut resolver);
        assert_eq!(calls(), MAX_PENDING);
        assert!(resolver.deadline().is_none());

        let replacement = Session {
            uri: fixture.session.uri.clone(),
            id: "new-session".into(),
        };
        resolver.update(
            &fixture.shared,
            &fixture.target,
            &replacement,
            vec![json!({"p":"new-source"})],
        );
        fixture.start(&mut resolver);
        assert_eq!(calls(), MAX_PENDING + 1);
    }

    #[test]
    fn fatal_session_errors_do_not_start_more_queries() {
        for code in [-32900, -32901, -32902] {
            let fixture = Fixture::new();
            let mut resolver = Resolver::default();
            fixture.update(
                &mut resolver,
                (0..5).map(|n| json!({"p":n.to_string()})).collect(),
            );
            fixture.start(&mut resolver);
            let id = resolver.pending.keys().next().unwrap().clone();
            assert!(fixture.answer(
                &mut resolver,
                id,
                Err(ResponseError {
                    code,
                    message: "Expired session or stopped Lean worker".into(),
                })
            ));
            assert_eq!(fixture.output.messages().len(), MAX_PENDING);
            assert_eq!(resolver.pending.len(), MAX_PENDING - 1);
            assert_eq!(resolver.queue.len(), 1);
        }
    }

    #[test]
    fn each_definition_list_is_bounded() {
        let fixture = Fixture::new();
        let mut resolver = Resolver::default();
        fixture.update(&mut resolver, vec![json!({"p":"many"})]);
        fixture.start(&mut resolver);
        let id = resolver.pending.keys().next().unwrap().clone();
        assert!(fixture.answer(
            &mut resolver,
            id,
            Ok(Value::Array((0..100).map(location).collect()))
        ));
        assert_eq!(resolver.definitions()["p:many"].len(), MAX_LOCATIONS);
        assert_eq!(
            resolver.definitions()["p:many"][0]
                .target_selection_range
                .start
                .line,
            0
        );
    }
}
