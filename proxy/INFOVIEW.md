# InfoView backend

The proxy owns communication with Lean, document versions, RPC sessions, and reference lifetimes. Markdown and a future GPUI view consume that data. The backend is part of this project; it does not require a separate service or published crate.

## Connecting a native view

Use `view::channel()` to create a `ViewClient` and `ViewBackend`. Keep the client in the frontend and pass the backend to `run_with_view` on a background thread, together with the existing editor/server LSP streams. Both presentations can run together. The normal `run` entry point keeps Markdown output without constructing frontend JSON snapshots.

`ViewClient::subscribe()` returns coalesced notifications. After a notification, read `latest()` for an immutable `Arc<Snapshot>`. Intermediate updates can be skipped; the channel retains at most one notification per subscriber. `latest()` is `None` before the first update.

Each snapshot has a monotonically increasing `id` and a JSON `data` object with `schemaVersion: 1`:

| Field | Contents |
| --- | --- |
| `target` | Source URI, zero-based UTF-16 position, and document version; `null` without an active source. |
| `sessionId` | Opaque session identity, so reconnecting invalidates snapshots even when their text is unchanged. Calls always use the session owned by the backend. |
| `goals` | Structured tactic goals and expected type, including tagged expressions, context, and tactic differences; plain fallback is distinguished by `kind`. |
| `diagnostics` | Ordinary diagnostics and proof status. |
| `interactiveDiagnostics` | Rich messages with expression, goal, widget alternative, and trace metadata, or `null` while unavailable. |
| `stale`, `error`, `termError`, `elaborating` | Update, failure, and elaboration state. An expected-type failure is separate from the main goal and does not disable its valid expression interactions. |
| `filters` | Current context display preferences. |
| `capabilities` | Whether interactive calls have a usable session. |

Do not flatten tagged text before rendering a native view: its tags identify the expressions and lazy trace children that can be queried. The public `infoview` module contains the corresponding goal, diagnostic, popup, and navigation models. Widget data is retained, but executing JavaScript/React widgets is outside this native backend.

## Interactions

`ViewClient::request(Action)` immediately returns a `Ticket`. Poll `Ticket::try_recv()` from UI integration code; never wait for Lean on the GPUI event loop. `recv_timeout()` is available for background workers and tests.

Actions address a JSON pointer in either the current snapshot's `data` (`Source::Snapshot { id }`) or an earlier RPC result's `value` (`Source::Result { handle }`). The pointer must select the RPC reference itself, rather than the whole surrounding tag. For example:

```rust,no_run
use lean_proxy::view::{Action, Source};

# fn inspect(client: &lean_proxy::view::ViewClient, snapshot: &lean_proxy::view::Snapshot) {
let mut ticket = client.request(Action::Inspect {
    source: Source::Snapshot { id: snapshot.id },
    path: "/goals/tactic/goals/0/type/tag/0/info".into(),
});
// Save the ticket and poll it later. Walk the actual TaggedText tree to find
// the path for the expression under the pointer; this example path is not fixed.
# let _ = ticket.try_recv();
# }
```

| Action | Lean RPC / response |
| --- | --- |
| `Inspect` | `infoToInteractive`: expression type, explicit expression, and documentation (`InfoPopup`). |
| `Navigate` | `getGoToLocation`: declaration, definition, or type locations (`LocationLink[]`). The frontend chooses how to open them. |
| `ExpandTrace` | `lazyTraceChildrenToInteractive`: child messages, potentially containing further lazy nodes. |
| `Release` | Release a result handle when its popup or expanded content is discarded. |

Successful queries return `Reply::Rpc { handle, value }`. References in the value belong to that handle. Nested queries use `Source::Result`; copying JSON does not extend the Lean reference lifetime. Dropping an unread ticket cancels its pending query or releases its unread result.

Old snapshot IDs, changed documents/positions, replaced goal/message data, retired sessions, and released handles are rejected. Pure progress updates preserve existing result handles. Use the newest snapshot ID when starting another interaction. A frontend should discard popups when its source context changes and retry only using current data.

The backend bounds unconsumed tickets to 32, pending RPCs to 16, and retained results to 32. Results beyond the limit evict the oldest handle. Calls time out after 15 seconds. Cancelled replies still release newly received references; repeatedly unanswered cancellations eventually rotate the session. Disabling InfoView or stopping the backend completes waiting tickets with an error.

## Markdown behavior

Goals, context, and tactic differences use the same structured data. Rich diagnostics are fetched after diagnostic updates, independently of cursor goal requests, and merged with plain messages. Missing RPCs and messages available only through ordinary LSP diagnostics keep their plain output.

When InfoView is enabled, the proxy sets Lean's `initializationOptions.hasWidgets` to `true`. Despite its name, Lean requires this option to preserve expression/goal embeds and lazy trace references in diagnostic RPCs. The proxy handles these structures and uses widget text alternatives; it does not load or execute JavaScript. Other initialization options and the editor's RPC wire-format negotiation are preserved.

Lean then represents trace embeds as `(trace)` in ordinary LSP diagnostics. Their text and children remain available through rich diagnostics in InfoView. This follows Lean's interactive-diagnostic conversion; it is not a request to expand every trace eagerly.

Markdown renders embedded expressions and goals, widget text alternatives, and trace children already supplied by Lean. Lazy children remain on demand for an interactive frontend. Rendering limits depth, node count, and character count, and labels truncated content. It never eagerly expands a trace tree.

The header and message positions link to their Lean source. Messages use the diagnostic's actual range for navigation and its enclosing `fullRange` for cursor coverage. Known source links do not need an RPC query.

Structured goals and messages collect visible expression references and show **Definitions** links outside their Lean code blocks. Since Markdown preview has no extension callback for expression clicks, the worker prefetches definition locations after 250 ms of stability, with at most 32 unique references per displayed snapshot and four concurrent calls. Missing definitions are cached as well. Queries do not block goal display; completed links are written in short batches. Cursor, version, session, or source-data changes cancel old lookups before releasing their source references. Navigation uses `targetSelectionRange`, rather than the whole declaration's range.

Links use encoded local paths relative to the Markdown file where possible. Open source buffers supply the UTF-16-to-Zed-column conversion, including unsaved edits. Unopened targets link to the definition's line without guessing its column or reading source files from disk.

The current integration does not provide a GPUI window, arbitrary mouse-event callbacks for Markdown, expression popups, pinned positions, or arbitrary React widgets. Markdown navigation uses ordinary precomputed file links; the channel supplies queries and trace expansion for a native frontend to connect to its own events.
