//! LSP proxy between Zed and the Lean server.
//!
//! All traffic is forwarded unchanged, except that the proxy:
//! - learns the cursor position from requests Zed sends on cursor movement
//!   (`textDocument/documentHighlight`, `textDocument/codeAction`);
//! - requests structured goals via Lean's widget RPCs (with plain-goal fallback),
//!   and renders their context, tactic diffs and expected types as Markdown;
//! - optionally appends the tactic state to hover responses;
//! - optionally asks Zed to open the infoview file via `window/showDocument`;
//! - expands Unicode abbreviations (`\R` → `ℝ`) via `workspace/applyEdit` and completions;
//! - shows the available input abbreviations when hovering Unicode symbols;
//! - opens the infoview and complete Unicode abbreviation reference through LSP commands;
//! - optionally marks declarations as proved (✅), using `sorry` (⚠️) or failing (❌).
//!
//! Modules:
//! - [`framing`]: LSP `Content-Length` framing, lazily parsed messages;
//! - [`lsp`]: request ids, positions, diagnostics, JSON-RPC envelopes;
//! - `shared`: output streams and the router for the proxy's own requests;
//! - `client`: Zed → Lean direction (cursor, `initialize`, documents, abbreviations);
//! - `commands`: LSP commands for opening the infoview and abbreviation reference;
//! - `server`: Lean → Zed direction (routing our responses, diagnostics, progress);
//! - `hover`: merging Unicode input hints and tactic state into hover responses;
//! - `goals`: the worker that requests goals and writes the infoview file;
//! - `rpc`: Lean RPC session envelopes and reference ownership;
//! - `infoview`: structured goals and tagged expression data;
//! - `render`: Markdown rendering;
//! - `document`: mirrors of open documents (UTF-16 positions);
//! - `abbrev`: the abbreviation table and when to replace;
//! - `status`: declaration status as diagnostics;
//! - `uri`: `file://` helpers.

mod abbrev;
mod client;
mod commands;
mod document;
pub mod framing;
mod goals;
mod hover;
pub mod infoview;
pub mod lsp;
mod navigation;
mod render;
mod rpc;
mod server;
mod shared;
mod status;
mod uri;
pub mod view;

pub use infoview::GoalFilters;
pub use shared::log;

use shared::Shared;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;

pub struct Config {
    pub goals_file: PathBuf,
    /// Generate the InfoView file and offer tactic-state hover.
    pub infoview: bool,
    pub hover: bool,
    pub auto_open: bool,
    /// Which structured hypotheses and local values to show in Markdown.
    pub goal_filters: GoalFilters,
    pub abbreviations: bool,
    /// Declaration status (✅ / ⚠️ / ❌) in the editor's diagnostics.
    pub status: bool,
}

impl Config {
    pub fn new(goals_file: PathBuf) -> Self {
        Self {
            goals_file,
            infoview: true,
            hover: true,
            auto_open: true,
            goal_filters: GoalFilters::default(),
            abbreviations: true,
            status: true,
        }
    }

    pub(crate) fn goal_hover(&self) -> bool {
        self.infoview && self.hover
    }
}

/// Runs the proxy until either side closes its stream.
pub fn run(
    config: Config,
    client_in: impl Read + Send + 'static,
    client_out: impl Write + Send + 'static,
    server_in: impl Write + Send + 'static,
    server_out: impl Read + Send + 'static,
) -> io::Result<()> {
    let (_, mut backend) = view::channel();
    backend.enabled = false;
    run_inner(
        config, client_in, client_out, server_in, server_out, backend,
    )
}

/// Runs the LSP proxy with a separate, nonblocking InfoView client.
///
/// A native UI can keep the `ViewClient` on its UI thread and run this function
/// on a background thread. UI requests never share or compete for the LSP input.
pub fn run_with_view(
    config: Config,
    client_in: impl Read + Send + 'static,
    client_out: impl Write + Send + 'static,
    server_in: impl Write + Send + 'static,
    server_out: impl Read + Send + 'static,
    backend: view::ViewBackend,
) -> io::Result<()> {
    run_inner(
        config, client_in, client_out, server_in, server_out, backend,
    )
}

fn run_inner(
    config: Config,
    client_in: impl Read + Send + 'static,
    client_out: impl Write + Send + 'static,
    server_in: impl Write + Send + 'static,
    server_out: impl Read + Send + 'static,
    backend: view::ViewBackend,
) -> io::Result<()> {
    if config.infoview {
        goals::prepare(&config.goals_file);
    }

    let events_tx = backend.events;
    let events_rx = backend.receiver;
    let (hover_tx, hover_rx) = mpsc::channel();
    let mut shared = Shared::new(config, client_out, server_in, events_tx, hover_tx);
    shared.view = backend.hub;
    shared.view_enabled = backend.enabled;
    let shared = Arc::new(shared);
    if !shared.config.infoview {
        shared.view.close(lsp::ResponseError {
            code: -32803,
            message: "InfoView is disabled".into(),
        });
    }
    let (done_tx, done_rx) = mpsc::channel::<io::Result<()>>();

    let done = done_tx.clone();
    spawn(&shared, move |s| {
        let _ = done.send(client::forward(s, client_in));
    });
    spawn(&shared, move |s| {
        let result = server::forward(s, server_out);
        if s.config.infoview {
            let (tx, rx) = mpsc::channel();
            s.event(shared::Event::Stopped(tx));
            let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        }
        let _ = done_tx.send(result);
    });
    if shared.config.infoview {
        spawn(&shared, move |s| goals::worker(s, events_rx));
    }
    if shared.config.goal_hover() {
        spawn(&shared, move |s| hover::timer(s, hover_rx));
    }

    let result = done_rx.recv().unwrap_or(Ok(()));
    if shared.config.infoview {
        let (tx, rx) = mpsc::channel();
        shared.event(shared::Event::Stopped(tx));
        let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
    }
    shared.view.close(lsp::ResponseError {
        code: -32901,
        message: "Lean language server stopped".into(),
    });
    result
}

fn spawn(shared: &Arc<Shared>, f: impl FnOnce(&Shared) + Send + 'static) {
    let shared = shared.clone();
    thread::spawn(move || f(&shared));
}
