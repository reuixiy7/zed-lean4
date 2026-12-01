//! The tactic state and expected type, using Lean's structured goal information.

use super::Links;
use super::code::push_code;
use crate::infoview::{
    GoalFilters, Goals, InteractiveHypothesis, TacticGoals, TaggedText, TermGoal,
};

/// Appends goals and expected type; returns whether anything was written.
pub fn render(
    out: &mut String,
    goals: &Goals,
    filters: &GoalFilters,
    links: &mut Links<'_>,
) -> bool {
    let mut wrote = false;
    let mut marked = false;
    if let Some(tactic) = &goals.tactic {
        wrote = true;
        match tactic {
            TacticGoals::Interactive(goals) => {
                if goals.is_empty() {
                    out.push_str("## ✅ No goals\n\n");
                }
                for (index, goal) in goals.iter().enumerate() {
                    out.push_str(&heading(index, goals.len(), goal.user_name.as_deref()));
                    let mut body = context(
                        &goal.hyps,
                        filters,
                        goal.is_inserted,
                        goal.is_removed,
                        &mut marked,
                    );
                    let prefix = goal.goal_prefix.as_deref().unwrap_or("⊢ ");
                    append_marked(
                        &mut body,
                        &format!("{prefix}{}", goal.ty.text()),
                        marker(goal.is_inserted, goal.is_removed, goal.ty.has_diff()),
                        &mut marked,
                    );
                    push_code(out, &body);
                    links.tagged(
                        out,
                        std::iter::once(&goal.ty).chain(context_expressions(&goal.hyps, filters)),
                    );
                }
            }
            TacticGoals::Plain(goals) => {
                if goals.is_empty() {
                    out.push_str("## ✅ No goals\n\n");
                }
                for (index, goal) in goals.iter().enumerate() {
                    let (case, body) = split_case(goal);
                    out.push_str(&heading(index, goals.len(), case));
                    // Plain output does not identify tactics or expressions. Do not
                    // guess a diff by comparing unrelated cursor or line positions.
                    push_code(out, body);
                }
            }
        }
    }
    if let Some(term) = &goals.term
        && !is_duplicate(term, goals.tactic.as_ref())
    {
        wrote = true;
        out.push_str("## Expected type\n\n");
        match term {
            TermGoal::Interactive(goal) => {
                let mut body = context(&goal.hyps, filters, false, false, &mut marked);
                append_marked(
                    &mut body,
                    &format!("⊢ {}", goal.ty.text()),
                    marker(false, false, goal.ty.has_diff()),
                    &mut marked,
                );
                push_code(out, &body);
                links.tagged(
                    out,
                    std::iter::once(&goal.ty).chain(context_expressions(&goal.hyps, filters)),
                );
            }
            TermGoal::Plain(goal) => push_code(out, goal),
        }
    }
    if marked {
        out.push_str("_Lean tactic diff: + inserted · − removed · ✱ changed expression._\n\n");
    }
    wrote
}

/// Only suppress an expected type when its complete context is also displayed.
/// Comparing target types alone hides locals introduced inside a term.
fn is_duplicate(term: &TermGoal, tactic: Option<&TacticGoals>) -> bool {
    match (term, tactic) {
        (TermGoal::Interactive(term), Some(TacticGoals::Interactive(goals))) => {
            goals.iter().any(|goal| {
                !goal.is_removed
                    && goal.goal_prefix.as_deref().unwrap_or("⊢ ") == "⊢ "
                    && goal.ty.text() == term.ty.text()
                    && same_context(&goal.hyps, &term.hyps)
            })
        }
        (TermGoal::Plain(term), Some(TacticGoals::Plain(goals))) => goals
            .iter()
            .any(|goal| split_case(goal).1.trim() == term.trim()),
        _ => false,
    }
}

fn same_context(left: &[InteractiveHypothesis], right: &[InteractiveHypothesis]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.names == right.names
                && left.ty.text() == right.ty.text()
                && left.val.as_ref().map(TaggedText::text)
                    == right.val.as_ref().map(TaggedText::text)
                && left.is_instance == right.is_instance
                && left.is_type == right.is_type
                && !left.is_removed
                && !right.is_removed
        })
}

fn context(
    hypotheses: &[InteractiveHypothesis],
    filters: &GoalFilters,
    inserted: bool,
    removed: bool,
    marked: &mut bool,
) -> String {
    let mut out = String::new();
    for hypothesis in hypotheses {
        if (hypothesis.is_instance && !filters.show_instances)
            || (hypothesis.is_type && !filters.show_types)
        {
            continue;
        }
        let names: Vec<_> = hypothesis
            .names
            .iter()
            .filter(|name| !name.contains("[anonymous]"))
            .filter(|name| filters.show_inaccessible || !name.contains('✝'))
            .map(String::as_str)
            .collect();
        if names.is_empty() {
            continue;
        }
        let mut text = format!("{} : {}", names.join(" "), hypothesis.ty.text());
        let value = hypothesis.val.as_ref().filter(|_| filters.show_let_values);
        if let Some(value) = value {
            text.push_str(" := ");
            text.push_str(&value.text());
        }
        append_marked(
            &mut out,
            &text,
            marker(
                hypothesis.is_inserted || inserted,
                hypothesis.is_removed || removed,
                hypothesis.ty.has_diff() || value.is_some_and(TaggedText::has_diff),
            ),
            marked,
        );
    }
    out
}

fn context_expressions<'a>(
    hypotheses: &'a [InteractiveHypothesis],
    filters: &'a GoalFilters,
) -> impl Iterator<Item = &'a TaggedText> {
    hypotheses
        .iter()
        .filter(move |hypothesis| {
            (!hypothesis.is_instance || filters.show_instances)
                && (!hypothesis.is_type || filters.show_types)
                && hypothesis.names.iter().any(|name| {
                    !name.contains("[anonymous]")
                        && (filters.show_inaccessible || !name.contains('✝'))
                })
        })
        .flat_map(move |hypothesis| {
            std::iter::once(&hypothesis.ty).chain(
                hypothesis
                    .val
                    .iter()
                    .filter(move |_| filters.show_let_values),
            )
        })
}

fn marker(inserted: bool, removed: bool, changed: bool) -> Option<&'static str> {
    match (inserted, removed, changed) {
        (true, false, _) => Some("  -- +"),
        (false, true, _) => Some("  -- −"),
        (true, true, _) | (_, _, true) => Some("  -- ✱"),
        _ => None,
    }
}

fn append_marked(out: &mut String, text: &str, marker: Option<&str>, marked: &mut bool) {
    out.push_str(text.trim_end());
    if let Some(marker) = marker {
        out.push_str(marker);
        *marked = true;
    }
    out.push('\n');
}

fn heading(index: usize, count: usize, case: Option<&str>) -> String {
    let mut heading = match (index, count) {
        (0, 1) => "## Goal".to_owned(),
        (0, count) => format!("## Goal 1 of {count}"),
        (index, count) => format!("### Goal {} of {count}", index + 1),
    };
    if let Some(case) = case.filter(|case| !case.is_empty()) {
        let text = format!("case {}", case.replace(['\r', '\n'], " "));
        let longest = text
            .split(|character| character != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        let fence = "`".repeat(longest + 1);
        let padding = if text.ends_with('`') { " " } else { "" };
        heading.push_str(&format!(" · {fence}{padding}{text}{padding}{fence}"));
    }
    heading.push_str("\n\n");
    heading
}

/// Plain servers include the case heading in the pretty-printed goal.
fn split_case(goal: &str) -> (Option<&str>, &str) {
    match goal.strip_prefix("case ") {
        Some(rest) => {
            let (name, body) = rest.split_once('\n').unwrap_or((rest, ""));
            (Some(name.trim()), body)
        }
        None => (None, goal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infoview::{parse_tactic, parse_term};
    use serde_json::{Value, json};

    fn render_goals(tactic: Value, term: Value, interactive: bool, filters: GoalFilters) -> String {
        let mut out = String::new();
        render(
            &mut out,
            &Goals {
                tactic: parse_tactic(tactic, interactive).unwrap(),
                term: parse_term(term, interactive).unwrap(),
            },
            &filters,
            &mut Links::default(),
        );
        out
    }

    #[test]
    fn plain_single_multiple_and_no_goals_preserve_text() {
        let md = render_goals(
            json!({"goals": ["x : Nat\n⊢ x = x"]}),
            Value::Null,
            false,
            GoalFilters::default(),
        );
        assert!(
            md.starts_with("## Goal\n\n```lean\nx : Nat\n⊢ x = x\n```"),
            "{md}"
        );
        let md = render_goals(
            json!({"goals": ["case a\n⊢ A", "⊢ B"]}),
            Value::Null,
            false,
            GoalFilters::default(),
        );
        assert!(
            md.contains("## Goal 1 of 2 · `case a`\n\n```lean\n⊢ A\n```"),
            "{md}"
        );
        assert!(md.contains("### Goal 2 of 2\n\n```lean\n⊢ B\n```"), "{md}");
        assert!(!md.contains('✱'), "{md}");
        for interactive in [false, true] {
            assert_eq!(
                render_goals(
                    json!({"goals": []}),
                    Value::Null,
                    interactive,
                    GoalFilters::default()
                ),
                "## ✅ No goals\n\n"
            );
        }
    }

    #[test]
    fn server_diff_is_used_for_every_goal_and_changed_expression() {
        let md = render_goals(
            json!({"goals": [
                {"hyps": [
                    {"names": ["h"], "type": {"text": "True"}, "isInserted": true},
                    {"names": ["old"], "type": {"text": "False"}, "isRemoved": true},
                    {"names": ["v"], "type": {"text": "Nat"}, "val": {"tag": [{"diffStatus": "wasChanged"}, {"text": "1"}]}}
                ], "type": {"tag": [{"diffStatus": "willChange"}, {"text": "True"}]}, "userName": "first"},
                {"hyps": [], "type": {"text": "False"}, "isRemoved": true},
                {"hyps": [{"names": ["x"], "type": {"text": "Nat"}}], "type": {"text": "x = x"}, "isInserted": true}
            ]}),
            Value::Null,
            true,
            GoalFilters::default(),
        );
        for expected in [
            "h : True  -- +",
            "old : False  -- −",
            "v : Nat := 1  -- ✱",
            "⊢ True  -- ✱",
            "⊢ False  -- −",
            "x : Nat  -- +",
            "⊢ x = x  -- +",
        ] {
            assert!(md.contains(expected), "missing {expected}: {md}");
        }
        assert_eq!(md.matches("_Lean tactic diff:").count(), 1, "{md}");
    }

    #[test]
    fn filters_use_structured_properties_and_preserve_multiline_text() {
        let tactic = json!({"goals": [{"hyps": [
            {"names": ["α"], "type": {"text": "Type"}, "isType": true},
            {"names": ["inst"], "type": {"text": "Inhabited α"}, "isInstance": true},
            {"names": ["hidden✝", "visible", "[anonymous]"], "type": {"append": [{"text": "∀ n,\n"}, {"text": "  n = n"}]}},
            {"names": ["[anonymous]"], "type": {"text": "anonymous type"}},
            {"names": ["n"], "type": {"text": "Nat"}, "val": {"tag": [{"diffStatus": "wasInserted"}, {"text": "123"}]}}
        ], "type": {"text": "True"}}]});
        let filters = GoalFilters {
            show_instances: false,
            show_types: false,
            show_inaccessible: false,
            show_let_values: false,
        };
        let md = render_goals(tactic.clone(), Value::Null, true, filters);
        assert!(md.contains("visible : ∀ n,\n  n = n"), "{md}");
        assert!(md.contains("n : Nat\n"), "{md}");
        for hidden in [
            "α :",
            "inst :",
            "hidden✝",
            "[anonymous]",
            "anonymous type",
            "123",
            "✱",
        ] {
            assert!(!md.contains(hidden), "unexpected {hidden}: {md}");
        }
        let md = render_goals(tactic, Value::Null, true, GoalFilters::default());
        assert!(md.contains("α : Type"), "{md}");
        assert!(md.contains("inst : Inhabited α"), "{md}");
        assert!(md.contains("hidden✝ visible :"), "{md}");
        assert!(md.contains("n : Nat := 123  -- ✱"), "{md}");
    }

    #[test]
    fn conversion_prefix_and_case_names_are_preserved_safely() {
        let md = render_goals(
            json!({"goals": [{"hyps": [], "type": {"text": "f x"}, "goalPrefix": "∣ ", "userName": "foo`bar\n# next"}]}),
            Value::Null,
            true,
            GoalFilters::default(),
        );
        assert!(md.contains("## Goal · ``case foo`bar # next``"), "{md}");
        assert!(md.contains("\n∣ f x\n"), "{md}");
        assert!(!md.contains("\n# next"), "{md}");
        assert!(heading(0, 1, Some("a``")).contains("``` case a`` ```"));
    }

    #[test]
    fn expected_type_is_hidden_only_with_equivalent_full_context() {
        let tactic = json!({"goals": [{"hyps": [{"names": ["x"], "type": {"text": "Nat"}}], "type": {"text": "x = x"}}]});
        let term =
            json!({"hyps": [{"names": ["x"], "type": {"text": "Nat"}}], "type": {"text": "x = x"}});
        assert!(
            !render_goals(tactic.clone(), term.clone(), true, GoalFilters::default())
                .contains("Expected type")
        );
        let mut locals = term;
        locals["hyps"]
            .as_array_mut()
            .unwrap()
            .push(json!({"names": ["local"], "type": {"text": "Bool"}}));
        let md = render_goals(tactic, locals, true, GoalFilters::default());
        assert!(
            md.contains("## Expected type\n\n```lean\nx : Nat\nlocal : Bool\n⊢ x = x"),
            "{md}"
        );
        let tactic = json!({"goals": ["x : Nat\n⊢ x = x"]});
        assert!(
            !render_goals(
                tactic.clone(),
                json!({"goal": "x : Nat\n⊢ x = x"}),
                false,
                GoalFilters::default()
            )
            .contains("Expected type")
        );
        assert!(
            render_goals(
                tactic,
                json!({"goal": "x = x"}),
                false,
                GoalFilters::default()
            )
            .contains("Expected type")
        );
    }

    #[test]
    fn changed_let_values_do_not_disappear_during_deduplication() {
        let tactic = json!({"goals": [{"hyps": [{"names": ["n"], "type": {"text": "Nat"}, "val": {"text": "1"}}], "type": {"text": "Nat"}}]});
        let term = json!({"hyps": [{"names": ["n"], "type": {"text": "Nat"}, "val": {"text": "2"}}], "type": {"text": "Nat"}});
        let md = render_goals(tactic, term, true, GoalFilters::default());
        assert!(md.contains("Expected type"), "{md}");
        assert!(md.contains("n : Nat := 2"), "{md}");
    }
}
