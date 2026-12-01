//! Diagnostics: at the cursor line, counts, and all messages of the file.

use super::Links;
use super::code::push_code;
use super::interactive;
use crate::infoview::{InteractiveDiagnostic, SourcePosition, SourceRange};
use crate::lsp::{Diagnostic, Severity};
use std::collections::{HashMap, VecDeque};

/// Messages shown in "All messages"; the rest is summarized.
const MAX_ROWS: usize = 50;

const PROVED: &str = "✅";

fn icon(d: &Message<'_>) -> &'static str {
    if d.accomplished() {
        return PROVED;
    }
    severity_icon(d.severity())
}

fn severity_icon(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "❌",
        Severity::Warning => "⚠️",
        Severity::Information => "ℹ️",
        Severity::Hint => "💡",
    }
}

/// Merge rich replacements with ordinary diagnostic metadata in linear time.
/// Same-range/severity messages match one-to-one, so co-located errors remain
/// distinct and silent declaration-status messages are never swallowed.
pub struct Messages<'a> {
    entries: Vec<Message<'a>>,
}

struct Message<'a> {
    plain: Option<&'a Diagnostic>,
    interactive: Option<&'a InteractiveDiagnostic>,
}

impl Message<'_> {
    fn range(&self) -> SourceRange {
        if let Some(interactive) = self.interactive {
            return interactive.effective_range();
        }
        let plain = self.plain.expect("message always has a source");
        SourceRange {
            start: SourcePosition {
                line: plain.start.line,
                character: plain.start.character,
            },
            end: SourcePosition {
                line: plain.end_line,
                character: plain.end_character,
            },
        }
    }

    fn severity(&self) -> Severity {
        self.interactive
            .filter(|diagnostic| diagnostic.severity.is_some())
            .map(InteractiveDiagnostic::severity)
            .or_else(|| self.plain.map(|diagnostic| diagnostic.severity))
            .unwrap_or(Severity::Information)
    }

    fn silent(&self) -> bool {
        self.plain.is_some_and(|diagnostic| diagnostic.silent)
            || self
                .interactive
                .is_some_and(|diagnostic| diagnostic.is_silent)
    }

    fn accomplished(&self) -> bool {
        self.plain.is_some_and(|diagnostic| diagnostic.accomplished)
            || self
                .interactive
                .is_some_and(InteractiveDiagnostic::accomplished)
    }
}

impl<'a> Messages<'a> {
    pub fn new(plain: &'a [Diagnostic], interactive: Option<&'a [InteractiveDiagnostic]>) -> Self {
        let mut entries: Vec<_> = plain
            .iter()
            .map(|diagnostic| Message {
                plain: Some(diagnostic),
                interactive: None,
            })
            .collect();
        if let Some(interactive) = interactive {
            let key = |range: SourceRange, severity: Severity, silent: bool, accomplished: bool| {
                (
                    range.start.line,
                    range.start.character,
                    range.end.line,
                    range.end.character,
                    severity as u8,
                    silent,
                    accomplished,
                )
            };
            let mut unmatched: HashMap<_, VecDeque<usize>> = HashMap::new();
            for (index, entry) in entries.iter().enumerate() {
                unmatched
                    .entry(key(
                        entry.range(),
                        entry.severity(),
                        entry.silent(),
                        entry.accomplished(),
                    ))
                    .or_default()
                    .push_back(index);
            }
            for diagnostic in interactive {
                let index = unmatched
                    .get_mut(&key(
                        diagnostic.effective_range(),
                        diagnostic.severity(),
                        diagnostic.is_silent,
                        diagnostic.accomplished(),
                    ))
                    .and_then(VecDeque::pop_front);
                if let Some(index) = index {
                    entries[index].interactive = Some(diagnostic);
                } else {
                    entries.push(Message {
                        plain: None,
                        interactive: Some(diagnostic),
                    });
                }
            }
        }
        Self { entries }
    }

    /// `❌ 2`, `⚠️ 1`, `✅ 5` (proved theorems) for the status line.
    pub fn counts(&self) -> Vec<String> {
        let (mut errors, mut warnings, mut proved) = (0, 0, 0);
        for d in &self.entries {
            match d.severity() {
                _ if d.accomplished() => proved += 1,
                _ if d.silent() => {}
                Severity::Error => errors += 1,
                Severity::Warning => warnings += 1,
                _ => {}
            }
        }
        [
            (severity_icon(Severity::Error), errors),
            (severity_icon(Severity::Warning), warnings),
            (PROVED, proved),
        ]
        .into_iter()
        .filter(|&(_, n)| n > 0)
        .map(|(icon, n)| format!("{icon} {n}"))
        .collect()
    }

    /// Appends the messages covering the cursor line; returns whether there were any.
    pub fn at_cursor(&self, out: &mut String, line: u64, links: &mut Links<'_>) -> bool {
        let mut any = false;
        for d in self.entries.iter().filter(|d| d.range().covers_line(line)) {
            if !any {
                out.push_str("## Messages\n\n");
                any = true;
            }
            push_message(out, d, links);
        }
        any
    }

    /// Appends full messages of the file, except silent ones.
    ///
    /// Bound the message count rather than truncating each message: expected/actual
    /// types and later lines of an error are often the information the user needs.
    pub fn all(&self, out: &mut String, links: &mut Links<'_>) {
        let mut sorted: Vec<_> = self.entries.iter().filter(|d| !d.silent()).collect();
        if sorted.is_empty() {
            return;
        }
        sorted.sort_by_key(|d| {
            (
                d.range().start.line,
                d.range().start.character,
                d.severity(),
            )
        });

        out.push_str(&format!("---\n\n## All messages ({})\n\n", sorted.len()));
        for d in sorted.iter().take(MAX_ROWS) {
            out.push_str("### ");
            push_message(out, d, links);
        }
        if sorted.len() > MAX_ROWS {
            out.push_str(&format!(
                "_… and {} more messages._\n\n",
                sorted.len() - MAX_ROWS
            ));
        }
    }
}

fn push_message(out: &mut String, diagnostic: &Message<'_>, links: &mut Links<'_>) {
    // fullRange determines which messages cover the cursor, while range points
    // at the actual error or command rather than its enclosing declaration.
    let start = diagnostic
        .interactive
        .map(|d| d.range.start)
        .or_else(|| {
            diagnostic.plain.map(|d| {
                let position = d.source_start.unwrap_or(d.start);
                SourcePosition {
                    line: position.line,
                    character: position.character,
                }
            })
        })
        .unwrap();
    let position = format!("{}:{}", start.line + 1, start.character + 1);
    let location = links
        .source(&position, start)
        .unwrap_or_else(|| format!("`{position}`"));
    out.push_str(&format!("{} {}\n\n", icon(diagnostic), location));
    if let Some(rich) = diagnostic.interactive {
        push_code(out, &interactive::message(&rich.message));
        links.tagged(out, [&rich.message]);
    } else if let Some(plain) = diagnostic.plain {
        push_code(out, &plain.message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn counts(diagnostics: &[Diagnostic]) -> Vec<String> {
        Messages::new(diagnostics, None).counts()
    }

    fn at_cursor(out: &mut String, diagnostics: &[Diagnostic], line: u64) -> bool {
        Messages::new(diagnostics, None).at_cursor(out, line, &mut Links::default())
    }

    fn all(out: &mut String, diagnostics: &[Diagnostic]) {
        Messages::new(diagnostics, None).all(out, &mut Links::default());
    }

    fn diag(severity: u64, line: u64, end: u64, message: &str) -> Diagnostic {
        Diagnostic::from_json(&json!({"severity": severity, "message": message,
               "range": {"start": {"line": line, "character": 2}, "end": {"line": end, "character": 0}}}))
        .unwrap()
    }

    #[test]
    fn counts_errors_and_warnings() {
        let d = [
            diag(1, 0, 0, "a"),
            diag(2, 1, 1, "b"),
            diag(2, 2, 2, "c"),
            diag(3, 3, 3, "d"),
        ];
        assert_eq!(counts(&d), ["❌ 1", "⚠️ 2"]);
        assert!(counts(&[]).is_empty());
    }

    fn proved(line: u64) -> Diagnostic {
        Diagnostic::from_json(&json!({"severity": 3, "message": "Goals accomplished!",
            "isSilent": true, "leanTags": [2],
            "range": {"start": {"line": line, "character": 0}, "end": {"line": line + 1, "character": 0}}}))
        .unwrap()
    }

    #[test]
    fn proved_theorems_are_counted_and_shown_only_at_cursor() {
        let d = [
            proved(0),
            proved(3),
            diag(2, 5, 5, "declaration uses 'sorry'"),
        ];
        assert_eq!(counts(&d), ["⚠️ 1", "✅ 2"]);

        let mut out = String::new();
        assert!(at_cursor(&mut out, &d, 0));
        assert!(out.contains("✅ `1:1`"), "{out}");

        let mut out = String::new();
        all(&mut out, &d);
        assert!(out.contains("## All messages (1)"), "{out}");
        assert!(!out.contains("Goals accomplished"), "{out}");
        let mut out = String::new();
        all(&mut out, &d[..2]);
        assert!(out.is_empty(), "{out}");
    }

    #[test]
    fn messages_at_cursor_line() {
        let d = [diag(3, 4, 6, "Nat : Type"), diag(1, 9, 9, "far")];
        let mut out = String::new();
        assert!(at_cursor(&mut out, &d, 5));
        assert!(
            out.contains("ℹ️ `5:3`\n\n```lean\nNat : Type\n```"),
            "{out}"
        );
        assert!(!out.contains("far"));
        assert!(!at_cursor(&mut String::new(), &d, 0));
    }

    #[test]
    fn all_messages_are_sorted_and_include_source_columns() {
        let d = [
            diag(1, 9, 9, "bad | `x`\nmore"),
            diag(2, 1, 1, "declaration uses 'sorry'"),
            diag(1, 1, 1, "error at the same position"),
        ];
        let mut out = String::new();
        all(&mut out, &d);
        let error = out.find("### ❌ `2:3`").expect(&out);
        let sorry = out.find("### ⚠️ `2:3`").expect(&out);
        let bad = out.find("### ❌ `10:3`").expect(&out);
        assert!(error < sorry && sorry < bad, "{out}");
        assert!(out.contains("bad | `x`\nmore"), "{out}");
    }

    #[test]
    fn all_messages_preserve_long_multiline_content_and_backticks() {
        let message = format!("{} | ````\nexpected: Nat\nactual: String", "a".repeat(150));
        let mut out = String::new();
        all(&mut out, &[diag(1, 0, 0, &message)]);
        assert!(
            out.contains(&format!("`````lean\n{message}\n`````")),
            "{out}"
        );
        assert!(!out.contains('…'), "{out}");
    }

    #[test]
    fn all_messages_limit_counts_only_visible_messages() {
        let mut diagnostics: Vec<_> = (0..MAX_ROWS + 2)
            .map(|line| diag(1, line as u64, line as u64, &format!("message {line}")))
            .collect();
        diagnostics.insert(0, proved(0));
        let mut out = String::new();
        all(&mut out, &diagnostics);
        assert!(out.contains("## All messages (52)"), "{out}");
        assert_eq!(out.matches("### ❌").count(), MAX_ROWS, "{out}");
        assert!(out.contains("message 49"), "{out}");
        assert!(!out.contains("message 50"), "{out}");
        assert!(!out.contains("Goals accomplished"), "{out}");
        assert!(out.ends_with("_… and 2 more messages._\n\n"), "{out}");
    }

    #[test]
    fn all_messages_empty_document_has_no_section() {
        let mut out = String::new();
        all(&mut out, &[]);
        assert!(out.is_empty());
    }

    fn rich(severity: u64, line: u64, end: u64, message: &str) -> InteractiveDiagnostic {
        serde_json::from_value(json!({"severity": severity, "message": {"tag": [{"expr": {"text": message}}, {"text": ""}]},
            "range": {"start": {"line": line, "character": 2}, "end": {"line": end, "character": 0}}})).unwrap()
    }

    #[test]
    fn rich_messages_replace_plain_once_and_preserve_unmatched_diagnostics() {
        let plain = [
            diag(1, 0, 0, "plain one"),
            diag(1, 0, 0, "plain two"),
            diag(2, 1, 1, "unmatched"),
        ];
        let rich = [
            rich(1, 0, 0, "rich one"),
            rich(1, 0, 0, "rich two"),
            rich(1, 2, 2, "rich only"),
        ];
        let messages = Messages::new(&plain, Some(&rich));
        assert_eq!(messages.counts(), ["❌ 3", "⚠️ 1"]);
        let mut out = String::new();
        messages.all(&mut out, &mut Links::default());
        assert!(out.contains("## All messages (4)"), "{out}");
        for text in ["rich one", "rich two", "rich only", "unmatched"] {
            assert_eq!(out.matches(text).count(), 1, "{out}");
        }
        assert!(
            !out.contains("plain one") && !out.contains("plain two"),
            "{out}"
        );
    }

    #[test]
    fn rich_messages_do_not_replace_co_located_silent_proof_status() {
        let plain = [proved(0)];
        let rich: InteractiveDiagnostic = serde_json::from_value(
            json!({"severity": 3, "message": {"text": "regular information"},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}}),
        )
        .unwrap();
        let rich = [rich];
        let messages = Messages::new(&plain, Some(&rich));
        assert_eq!(messages.counts(), ["✅ 1"]);
        let mut out = String::new();
        messages.all(&mut out, &mut Links::default());
        assert!(out.contains("## All messages (1)"), "{out}");
        assert!(out.contains("regular information"), "{out}");
        assert!(!out.contains("Goals accomplished"), "{out}");
        let mut at_cursor = String::new();
        messages.at_cursor(&mut at_cursor, 0, &mut Links::default());
        assert!(at_cursor.contains("✅ `1:1`"), "{at_cursor}");
        assert!(at_cursor.contains("regular information"), "{at_cursor}");
    }

    #[test]
    fn rich_silent_proof_replacements_are_counted_once() {
        let plain = [proved(0)];
        let rich =
            [
                serde_json::from_value(json!({"severity": 3, "isSilent": true, "leanTags": [2],
            "message": {"text": "Goals accomplished!"},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}}))
                .unwrap(),
            ];
        let messages = Messages::new(&plain, Some(&rich));
        assert_eq!(messages.counts(), ["✅ 1"]);
        let mut out = String::new();
        messages.all(&mut out, &mut Links::default());
        assert!(out.is_empty());
        assert!(messages.at_cursor(&mut out, 0, &mut Links::default()));
        assert_eq!(out.matches("Goals accomplished!").count(), 1);
    }

    #[test]
    fn absent_or_empty_rich_result_preserves_plain_fallback() {
        let plain = [diag(1, 0, 0, "plain fallback")];
        for rich in [None, Some([].as_slice())] {
            let messages = Messages::new(&plain, rich);
            assert_eq!(messages.counts(), ["❌ 1"]);
            let mut out = String::new();
            messages.all(&mut out, &mut Links::default());
            assert!(out.contains("plain fallback"), "{out}");
        }
    }

    #[test]
    fn full_ranges_control_rich_replacement_and_cursor_coverage() {
        let range =
            json!({"start": {"line": 2, "character": 0}, "end": {"line": 5, "character": 0}});
        let plain = [Diagnostic::from_json(&json!({"severity": 1, "message": "plain",
            "range": {"start": {"line": 3, "character": 2}, "end": {"line": 3, "character": 4}}, "fullRange": range})).unwrap()];
        let rich = [serde_json::from_value(json!({"severity": 1, "message": {"text": "rich"},
            "range": {"start": {"line": 3, "character": 2}, "end": {"line": 3, "character": 4}}, "fullRange": range})).unwrap()];
        let messages = Messages::new(&plain, Some(&rich));
        assert_eq!(messages.counts(), ["❌ 1"]);
        let mut out = String::new();
        assert!(messages.at_cursor(&mut out, 4, &mut Links::default()));
        assert!(out.contains("rich"), "{out}");
        assert!(!out.contains("plain"), "{out}");
        assert!(!messages.at_cursor(&mut String::new(), 5, &mut Links::default()));
    }
}
