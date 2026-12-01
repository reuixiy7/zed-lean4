//! Renders the infoview as Markdown for Zed's Markdown preview.
//!
//! Layout, top to bottom:
//! - status line: position, elaboration progress, error / warning counts (`header`);
//! - goals and expected type (`goals`);
//! - request errors, messages at the cursor line and all file messages (`messages`).

mod code;
mod expressions;
mod goals;
mod interactive;
mod links;
mod messages;
#[cfg(test)]
mod navigation_tests;

pub use crate::infoview::Goals;
pub use code::hover_goals;

use crate::document::Document;
use crate::infoview::{GoalFilters, InteractiveDiagnostic, SourcePosition, TaggedText};
use crate::lsp::{Diagnostic, ResponseError};
use crate::navigation::{Definitions, MAX_REFERENCES, reference_key};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// Source buffers keep links accurate even when their contents are unsaved.
pub type SourceBuffers = HashMap<String, Arc<Document>>;

#[derive(Default)]
pub struct Links<'a> {
    source: Option<(&'a str, &'a Path, &'a SourceBuffers)>,
    definitions: Option<&'a Definitions>,
    references: Vec<Value>,
    seen: HashSet<String>,
    limited: bool,
}

impl<'a> Links<'a> {
    pub fn new(
        uri: &'a str,
        markdown_file: &'a Path,
        buffers: &'a SourceBuffers,
        definitions: &'a Definitions,
    ) -> Self {
        Self {
            source: Some((uri, markdown_file, buffers)),
            definitions: Some(definitions),
            ..Self::default()
        }
    }

    fn location(&self, label: &str, uri: &str, position: SourcePosition) -> Option<String> {
        let (_, markdown_file, buffers) = self.source?;
        let line = buffers
            .get(uri)
            .map(|document| document.line(position.line));
        links::source_link(label, uri, &position, markdown_file, line)
    }

    fn source(&self, label: &str, position: SourcePosition) -> Option<String> {
        self.location(label, self.source?.0, position)
    }

    /// Links live outside fenced code so Zed can make them clickable.
    fn tagged<'b>(&mut self, out: &mut String, texts: impl IntoIterator<Item = &'b TaggedText>) {
        if self.source.is_none() {
            return;
        }
        let expressions = expressions::collect_many(texts);
        let mut rendered = Vec::new();
        let mut seen_links = HashSet::new();
        for expression in expressions {
            let Some(key) = reference_key(&expression.info) else {
                continue;
            };
            if !self.seen.contains(&key) {
                if self.seen.len() < MAX_REFERENCES {
                    self.seen.insert(key.clone());
                    self.references.push(expression.info);
                } else {
                    self.limited = true;
                }
            }
            let Some(locations) = self
                .definitions
                .and_then(|definitions| definitions.get(&key))
            else {
                continue;
            };
            if let Some(link) = locations.iter().find_map(|location| {
                self.location(
                    &expression.label,
                    &location.target_uri,
                    location.target_selection_range.start,
                )
            }) && seen_links.insert(link.clone())
            {
                rendered.push(link);
            }
        }
        if !rendered.is_empty() {
            out.push_str("Definitions: ");
            out.push_str(&rendered.join(" · "));
            out.push_str("\n\n");
        }
    }

    pub fn into_references(self) -> Vec<Value> {
        self.references
    }
}

pub struct View<'a> {
    /// Display name of the file, e.g. `Mathlib/Foo.lean`.
    pub file: &'a str,
    /// Zero-based LSP position.
    pub line: u64,
    pub character: u64,
    /// Line Lean is elaborating, while the file is being processed.
    pub elaborating: Option<u64>,
    /// Goals are from an earlier position or version; new ones are on the way.
    pub stale: bool,
    pub goals: &'a Goals,
    pub filters: &'a GoalFilters,
    /// An actual request failure, as distinct from a successful empty response.
    pub error: Option<&'a ResponseError>,
    /// All diagnostics of the file.
    pub diagnostics: &'a [Diagnostic],
    /// Structured replacements from the same document snapshot; `None` uses LSP text.
    pub interactive_diagnostics: Option<&'a [InteractiveDiagnostic]>,
}

pub const PLACEHOLDER: &str = "_Move the cursor inside a Lean file to see goals._\n";

pub fn render(view: &View, links: &mut Links<'_>) -> String {
    let mut out = String::new();
    let messages = messages::Messages::new(view.diagnostics, view.interactive_diagnostics);
    header(&mut out, view, &messages, links);
    let goals = goals::render(&mut out, view.goals, view.filters, links);
    if let Some(error) = view.error {
        out.push_str("## InfoView request failed\n\n");
        code::push_code(
            &mut out,
            &format!("{} (code {})", error.message, error.code),
        );
    }
    let at_cursor = messages.at_cursor(&mut out, view.line, links);
    if !goals && !at_cursor && !view.stale && view.error.is_none() {
        out.push_str("_No info at cursor._\n\n");
    }
    messages.all(&mut out, links);
    if links.limited || links.references.len() == MAX_REFERENCES {
        out.push_str("_Definition lookups are limited to 32 expressions per view._\n\n");
    }
    out
}

fn header(out: &mut String, view: &View, messages: &messages::Messages<'_>, links: &Links<'_>) {
    let position = format!("{}:{}:{}", view.file, view.line + 1, view.character + 1);
    let mut parts = vec![
        links
            .source(
                &position,
                SourcePosition {
                    line: view.line,
                    character: view.character,
                },
            )
            .unwrap_or_else(|| format!("`{position}`")),
    ];
    parts.push(match view.error {
        Some(error) if error.stopped() => "❌ Lean worker stopped".into(),
        Some(_) => "❌ request failed".into(),
        None => match view.elaborating {
            Some(line) => format!("⏳ elaborating line {}", line + 1),
            None if view.stale => "⏳ waiting for Lean".into(),
            None => "✓ ready".into(),
        },
    });
    if view.stale && view.error.is_none() {
        parts.push("_updating…_".into());
    }
    parts.extend(messages.counts());
    out.push_str(&parts.join(" · "));
    out.push_str("\n\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infoview::parse_tactic;
    use serde_json::json;

    fn render(view: &View<'_>) -> String {
        super::render(view, &mut Links::default())
    }

    fn view<'a>(goals: &'a Goals, filters: &'a GoalFilters) -> View<'a> {
        View {
            file: "A.lean",
            line: 0,
            character: 0,
            elaborating: None,
            stale: false,
            goals,
            filters,
            error: None,
            diagnostics: &[],
            interactive_diagnostics: None,
        }
    }

    #[test]
    fn full_view() {
        let goals = Goals {
            tactic: parse_tactic(
                json!({"goals": ["case succ\nn : Nat\n⊢ P (n + 1)", "case zero\n⊢ P 0"]}),
                false,
            )
            .unwrap(),
            ..Goals::default()
        };
        let diagnostics =
            [
                Diagnostic::from_json(&json!({"severity": 1, "message": "unsolved goals",
            "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 3}}}))
                .unwrap(),
            ];
        let md = render(&View {
            line: 2,
            character: 4,
            elaborating: Some(9),
            stale: true,
            diagnostics: &diagnostics,
            ..view(&goals, &GoalFilters::default())
        });
        assert!(
            md.starts_with("`A.lean:3:5` · ⏳ elaborating line 10 · _updating…_ · ❌ 1\n"),
            "{md}"
        );
        assert!(md.contains("## Goal 1 of 2 · `case succ`"), "{md}");
        assert!(md.contains("### Goal 2 of 2 · `case zero`"), "{md}");
        assert!(md.contains("## Messages"), "{md}");
        assert!(md.contains("## All messages (1)"), "{md}");
        assert!(!md.contains("No info"), "{md}");
    }

    #[test]
    fn empty_success_is_distinct_from_updating() {
        let goals = Goals::default();
        let filters = GoalFilters::default();
        let mut view = view(&goals, &filters);
        assert_eq!(
            render(&view),
            "`A.lean:1:1` · ✓ ready\n\n_No info at cursor._\n\n"
        );
        view.stale = true;
        let md = render(&view);
        assert!(md.contains("waiting for Lean"), "{md}");
        assert!(md.contains("updating…"), "{md}");
        assert!(!md.contains("No info"), "{md}");
        assert!(!md.contains("✓ ready"), "{md}");
    }

    #[test]
    fn failed_or_stopped_worker_is_not_reported_as_ready_or_empty() {
        for code in [-32603, -32901, -32902] {
            let error = ResponseError {
                code,
                message: "failed ```\nLean details".into(),
            };
            let md = render(&View {
                error: Some(&error),
                stale: true,
                ..view(&Goals::default(), &GoalFilters::default())
            });
            assert!(md.contains("## InfoView request failed"), "{md}");
            assert!(
                md.contains(&format!(
                    "````lean\nfailed ```\nLean details (code {code})\n````"
                )),
                "{md}"
            );
            assert!(!md.contains("✓ ready"), "{md}");
            assert!(!md.contains("No info"), "{md}");
            assert!(!md.contains("updating…"), "{md}");
            if code == -32603 {
                assert!(md.contains("❌ request failed"), "{md}");
            } else {
                assert!(md.contains("❌ Lean worker stopped"), "{md}");
            }
        }
    }

    #[test]
    fn rich_message_content_and_merged_counts_reach_the_markdown_view() {
        let diagnostics =
            [
                Diagnostic::from_json(&json!({"severity": 1, "message": "plain fallback",
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}}))
                .unwrap(),
            ];
        let rich = [serde_json::from_value(json!({"severity": 1,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
            "message": {"tag": [{"expr": {"text": "full ``` expression"}}, {"text": ""}]}}))
        .unwrap()];
        let md = render(&View {
            diagnostics: &diagnostics,
            interactive_diagnostics: Some(&rich),
            ..view(&Goals::default(), &GoalFilters::default())
        });
        assert!(md.starts_with("`A.lean:1:1` · ✓ ready · ❌ 1"), "{md}");
        assert!(md.contains("````lean\nfull ``` expression\n````"), "{md}");
        assert!(md.contains("## All messages (1)"), "{md}");
        assert!(!md.contains("plain fallback"), "{md}");
        assert!(!md.contains("No info"), "{md}");
    }
}
