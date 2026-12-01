//! Structured InfoView data shared by goal requests and presentation.
//!
//! These types follow Lean's built-in widget RPCs. Tagged text keeps its RPC
//! references and expression metadata even when a renderer only needs the text.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Text with nested expression information and optional tactic diff metadata.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum TaggedText {
    Text { text: String },
    Append { append: Vec<Self> },
    Tag { tag: (Value, Box<Self>) },
}

impl TaggedText {
    /// The pretty-printed contents, with metadata left out of the output.
    pub fn text(&self) -> String {
        let mut text = String::new();
        self.push_text(&mut text);
        text
    }

    fn push_text(&self, out: &mut String) {
        match self {
            Self::Text { text } => out.push_str(text),
            Self::Append { append } => {
                for part in append {
                    part.push_text(out);
                }
            }
            Self::Tag { tag: (_, body) } => body.push_text(out),
        }
    }

    /// Whether Lean marked any subexpression as changed, inserted or deleted.
    pub fn has_diff(&self) -> bool {
        match self {
            Self::Text { .. } => false,
            Self::Append { append } => append.iter().any(Self::has_diff),
            Self::Tag {
                tag: (metadata, body),
            } => {
                matches!(
                    metadata.get("diffStatus").and_then(Value::as_str),
                    Some(
                        "wasChanged"
                            | "willChange"
                            | "wasDeleted"
                            | "willDelete"
                            | "wasInserted"
                            | "willInsert"
                    )
                ) || body.has_diff()
            }
        }
    }
}

/// Variables which Lean grouped because they have the same type.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InteractiveHypothesis {
    pub names: Vec<String>,
    #[serde(rename = "type")]
    pub ty: TaggedText,
    #[serde(default)]
    pub val: Option<TaggedText>,
    /// Older servers do not include these identifiers.
    #[serde(default)]
    pub fvar_ids: Vec<Option<String>>,
    #[serde(default)]
    pub is_instance: bool,
    #[serde(default)]
    pub is_type: bool,
    #[serde(default)]
    pub is_inserted: bool,
    #[serde(default)]
    pub is_removed: bool,
}

/// A tactic-mode goal, including the server's actual tactic diff.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InteractiveGoal {
    pub hyps: Vec<InteractiveHypothesis>,
    #[serde(rename = "type")]
    pub ty: TaggedText,
    #[serde(default)]
    pub ctx: Value,
    #[serde(default)]
    pub user_name: Option<String>,
    /// Usually `⊢ `; conversion goals use `∣ `.
    #[serde(default)]
    pub goal_prefix: Option<String>,
    #[serde(default)]
    pub mvar_id: Option<String>,
    #[serde(default)]
    pub is_inserted: bool,
    #[serde(default)]
    pub is_removed: bool,
}

/// The expected type of a term and the local context in which it is typed.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InteractiveTermGoal {
    pub hyps: Vec<InteractiveHypothesis>,
    #[serde(rename = "type")]
    pub ty: TaggedText,
    #[serde(default)]
    pub ctx: Value,
    #[serde(default)]
    pub range: Value,
    #[serde(default)]
    pub term: Value,
}

/// Plain requests remain available for servers without the widget RPCs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "goals", rename_all = "snake_case")]
pub enum TacticGoals {
    Interactive(Vec<InteractiveGoal>),
    Plain(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "goal", rename_all = "snake_case")]
pub enum TermGoal {
    Interactive(InteractiveTermGoal),
    Plain(String),
}

/// Answers for one source position; absent info differs from no remaining goals.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Goals {
    pub tactic: Option<TacticGoals>,
    pub term: Option<TermGoal>,
}

/// Display filters corresponding to the official InfoView's hypothesis filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalFilters {
    pub show_instances: bool,
    pub show_types: bool,
    pub show_inaccessible: bool,
    pub show_let_values: bool,
}

impl Default for GoalFilters {
    fn default() -> Self {
        Self {
            show_instances: true,
            show_types: true,
            show_inaccessible: true,
            show_let_values: true,
        }
    }
}

/// UTF-16 source coordinates used by widget responses and navigation targets.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SourcePosition {
    pub line: u64,
    pub character: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SourceRange {
    pub start: SourcePosition,
    pub end: SourcePosition,
}

impl SourceRange {
    /// LSP ranges exclude their end; same-line empty ranges still locate a message.
    pub fn covers_line(&self, line: u64) -> bool {
        self.start.line <= line
            && (line < self.end.line
                || (line == self.end.line
                    && (self.end.character > 0 || self.start.line == self.end.line)))
    }
}

/// A Lean diagnostic whose message embeds expressions, goals, widgets or traces.
/// `TaggedText` retains the complete embed metadata, including RPC references.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InteractiveDiagnostic {
    pub range: SourceRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_range: Option<SourceRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<u64>,
    pub message: TaggedText,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_silent: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lean_tags: Vec<u64>,
    /// Preserve source/code/data/relatedInformation and future server fields.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl InteractiveDiagnostic {
    pub fn effective_range(&self) -> SourceRange {
        self.full_range.unwrap_or(self.range)
    }

    pub fn severity(&self) -> crate::lsp::Severity {
        match self.severity {
            Some(1) => crate::lsp::Severity::Error,
            Some(2) => crate::lsp::Severity::Warning,
            Some(4) => crate::lsp::Severity::Hint,
            _ => crate::lsp::Severity::Information,
        }
    }

    pub fn accomplished(&self) -> bool {
        self.lean_tags
            .contains(&crate::lsp::LEAN_TAG_GOALS_ACCOMPLISHED)
    }
}

/// Expression-popup contents returned by `infoToInteractive`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InfoPopup {
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub ty: Option<TaggedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr_explicit: Option<TaggedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// A source navigation target returned by `Lean.Widget.getGoToLocation`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LocationLink {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_selection_range: Option<SourceRange>,
    pub target_uri: String,
    pub target_range: SourceRange,
    pub target_selection_range: SourceRange,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// Decodes a successful goal response, never treating malformed data as no info.
pub fn parse_tactic(value: Value, interactive: bool) -> Result<Option<TacticGoals>, String> {
    #[derive(Deserialize)]
    struct Response<T> {
        goals: Vec<T>,
    }

    if value.is_null() {
        return Ok(None);
    }
    if interactive {
        serde_json::from_value::<Response<InteractiveGoal>>(value)
            .map(|response| Some(TacticGoals::Interactive(response.goals)))
            .map_err(|error| format!("Invalid interactive goals response: {error}"))
    } else {
        serde_json::from_value::<Response<String>>(value)
            .map(|response| Some(TacticGoals::Plain(response.goals)))
            .map_err(|error| format!("Invalid plain goals response: {error}"))
    }
}

/// Decodes a successful expected-type response, keeping the complete context.
pub fn parse_term(value: Value, interactive: bool) -> Result<Option<TermGoal>, String> {
    #[derive(Deserialize)]
    struct Response {
        goal: String,
    }

    if value.is_null() {
        return Ok(None);
    }
    if interactive {
        serde_json::from_value::<InteractiveTermGoal>(value)
            .map(|goal| Some(TermGoal::Interactive(goal)))
            .map_err(|error| format!("Invalid interactive term goal response: {error}"))
    } else {
        serde_json::from_value::<Response>(value)
            .map(|response| Some(TermGoal::Plain(response.goal)))
            .map_err(|error| format!("Invalid plain term goal response: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tagged_text_preserves_metadata_and_flattens_nested_parts() {
        let wire = json!({"append": [
            {"text": "f "},
            {"tag": [{"info": {"__rpcref": "17"}, "subexprPos": "18446744073709551616"},
                {"append": [{"text": "("}, {"tag": [{"info": {"p": "9"}}, {"text": "x"}]}, {"text": ")"}]}]}
        ]});
        let tagged: TaggedText = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(tagged.text(), "f (x)");
        assert!(!tagged.has_diff());
        assert_eq!(serde_json::to_value(tagged).unwrap(), wire);
    }

    #[test]
    fn all_official_diff_tags_are_recognized_recursively() {
        for status in [
            "wasChanged",
            "willChange",
            "wasDeleted",
            "willDelete",
            "wasInserted",
            "willInsert",
        ] {
            let tagged: TaggedText = serde_json::from_value(json!({"append": [
                {"text": "before "},
                {"tag": [{"info": {"p": "1"}}, {"tag": [{"diffStatus": status}, {"text": "x"}]}]}
            ]}))
            .unwrap();
            assert!(tagged.has_diff(), "{status}");
            assert_eq!(tagged.text(), "before x");
        }
        let unknown: TaggedText = serde_json::from_value(json!({
            "tag": [{"diffStatus": "unknown"}, {"text": "x"}]
        }))
        .unwrap();
        assert!(!unknown.has_diff());
    }

    #[test]
    fn null_differs_from_an_accomplished_goal_list() {
        for interactive in [false, true] {
            assert_eq!(parse_tactic(Value::Null, interactive), Ok(None));
            assert_eq!(parse_term(Value::Null, interactive), Ok(None));
        }
        assert_eq!(
            parse_tactic(json!({"goals": []}), true),
            Ok(Some(TacticGoals::Interactive(vec![])))
        );
        assert_eq!(
            parse_tactic(json!({"goals": []}), false),
            Ok(Some(TacticGoals::Plain(vec![])))
        );
    }

    #[test]
    fn structured_goal_keeps_conversion_prefix_and_hypothesis_properties() {
        let Some(TacticGoals::Interactive(goals)) = parse_tactic(
            json!({"goals": [{
                "hyps": [{
                    "names": ["α", "β✝"], "fvarIds": ["a", null],
                    "type": {"text": "Type"}, "val": {"text": "Nat"},
                    "isType": true, "isInstance": true, "isInserted": true
                }],
                "type": {"text": "f x"}, "goalPrefix": "∣ ",
                "userName": "lhs", "mvarId": "goal.1", "ctx": {"p": "2"},
                "isRemoved": true
            }]}),
            true,
        )
        .unwrap() else {
            panic!("expected an interactive goal");
        };
        let goal = &goals[0];
        assert_eq!(goal.goal_prefix.as_deref(), Some("∣ "));
        assert_eq!(goal.user_name.as_deref(), Some("lhs"));
        assert_eq!(goal.mvar_id.as_deref(), Some("goal.1"));
        assert_eq!(goal.ctx, json!({"p": "2"}));
        assert!(goal.is_removed);
        assert!(!goal.is_inserted);
        let hyp = &goal.hyps[0];
        assert_eq!(hyp.fvar_ids, vec![Some("a".into()), None]);
        assert!(hyp.is_type && hyp.is_instance && hyp.is_inserted);
        assert!(!hyp.is_removed);
        assert_eq!(hyp.val.as_ref().unwrap().text(), "Nat");
    }

    #[test]
    fn older_structured_fields_can_be_absent() {
        let Some(TacticGoals::Interactive(goals)) = parse_tactic(
            json!({"goals": [{"hyps": [{"names": ["x"], "type": {"text": "Nat"}}], "type": {"text": "True"}}]}),
            true,
        )
        .unwrap() else {
            panic!("expected an interactive goal");
        };
        assert!(goals[0].mvar_id.is_none());
        assert!(goals[0].goal_prefix.is_none());
        assert!(goals[0].hyps[0].fvar_ids.is_empty());
        assert!(goals[0].ctx.is_null());

        let Some(TermGoal::Interactive(term)) =
            parse_term(json!({"hyps": [], "type": {"text": "Nat"}}), true).unwrap()
        else {
            panic!("expected an interactive term goal");
        };
        assert!(term.range.is_null());
        assert!(term.term.is_null());
    }

    #[test]
    fn malformed_results_are_errors_instead_of_empty_information() {
        for value in [
            json!({}),
            json!({"goals": null}),
            json!({"goals": [null]}),
            json!({"goals": [{"hyps": []}]}),
            json!({"goals": [{"hyps": [], "type": {"tag": []}}]}),
            json!({"goals": [{"hyps": [], "type": {"text": 4}}]}),
        ] {
            assert!(parse_tactic(value.clone(), true).is_err(), "{value}");
        }
        assert!(parse_tactic(json!({"goals": ["valid", 42]}), false).is_err());
        assert!(parse_tactic(json!({"goals": ["plain text"]}), true).is_err());
        assert!(parse_term(json!({"goal": 42}), false).is_err());
        assert!(parse_term(json!({"goal": "plain text"}), true).is_err());
        assert!(parse_term(json!({"hyps": [], "type": {"append": [null]}}), true).is_err());
    }

    #[test]
    fn plain_fallbacks_are_parsed_without_discarding_context() {
        assert_eq!(
            parse_tactic(
                json!({"goals": ["x : Nat\n⊢ x = x"], "rendered": "ignored"}),
                false
            ),
            Ok(Some(TacticGoals::Plain(vec!["x : Nat\n⊢ x = x".into()])))
        );
        assert_eq!(
            parse_term(json!({"goal": "x : Nat\n⊢ Nat", "range": {}}), false),
            Ok(Some(TermGoal::Plain("x : Nat\n⊢ Nat".into())))
        );
    }

    #[test]
    fn hypothesis_filters_show_everything_by_default() {
        let filters = GoalFilters::default();
        assert!(filters.show_instances);
        assert!(filters.show_types);
        assert!(filters.show_inaccessible);
        assert!(filters.show_let_values);
    }

    #[test]
    fn interactive_diagnostic_retains_all_metadata_and_rpc_references() {
        let wire = json!({
            "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 7}},
            "fullRange": {"start": {"line": 1, "character": 0}, "end": {"line": 4, "character": 0}},
            "severity": 3, "isSilent": true, "leanTags": [2],
            "code": "lean-message", "data": {"future": true},
            "message": {"tag": [{"trace": {"cls": "Meta", "indent": 0,
                "msg": {"text": "result"}, "children": {"lazy": {"__rpcref": "123"}}, "collapsed": true}}, {"text": ""}]}
        });
        let diagnostic: InteractiveDiagnostic = serde_json::from_value(wire.clone()).unwrap();
        assert!(diagnostic.accomplished());
        assert!(diagnostic.is_silent);
        assert_eq!(diagnostic.severity(), crate::lsp::Severity::Information);
        assert_eq!(diagnostic.effective_range().start.line, 1);
        assert!(diagnostic.effective_range().covers_line(3));
        assert!(!diagnostic.effective_range().covers_line(4));
        assert_eq!(serde_json::to_value(diagnostic).unwrap(), wire);
    }

    #[test]
    fn optional_popup_and_navigation_fields_round_trip() {
        let popup = json!({"type": {"text": "Nat"}, "exprExplicit": {"tag": [{"info": {"p": "1"}}, {"text": "Nat.zero"}]}, "doc": "A natural number.", "future": 42});
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<InfoPopup>(popup.clone()).unwrap())
                .unwrap(),
            popup
        );
        let navigation = json!({"targetUri": "file:///A.lean",
            "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 0}},
            "targetSelectionRange": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 7}},
            "future": true});
        assert_eq!(
            serde_json::to_value(
                serde_json::from_value::<LocationLink>(navigation.clone()).unwrap()
            )
            .unwrap(),
            navigation
        );
    }
}
