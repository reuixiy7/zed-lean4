use super::*;
use crate::infoview::{Goals, parse_tactic};
use serde_json::json;

const URI: &str = "file:///tmp/project/Main.lean";

fn expr(id: &str, text: &str) -> Value {
    json!({"tag": [{"info": {"p": id}}, {"text": text}]})
}

fn view<'a>(goals: &'a Goals, filters: &'a GoalFilters) -> View<'a> {
    View {
        file: "Main.lean",
        line: 0,
        character: 3,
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
fn source_and_message_links_use_live_unicode_text_and_actual_range() {
    let buffers = HashMap::from([(URI.into(), Arc::new(Document::new("😀αdef\n".into(), 2)))]);
    let definitions = Definitions::new();
    let mut links = Links::new(
        URI,
        Path::new("/tmp/project/.lake/InfoView.md"),
        &buffers,
        &definitions,
    );
    let goals = Goals::default();
    let filters = GoalFilters::default();
    let diagnostics = [Diagnostic::from_json(&json!({
        "severity": 1, "message": "unsaved message",
        "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}},
        "fullRange": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}
    }))
    .unwrap()];
    let markdown = render(
        &View {
            diagnostics: &diagnostics,
            ..view(&goals, &filters)
        },
        &mut links,
    );
    assert!(
        markdown.starts_with("[Main.lean:1:4](../Main.lean#L1C3)"),
        "{markdown}"
    );
    assert!(
        markdown.contains("❌ [1:4](../Main.lean#L1C3)"),
        "{markdown}"
    );
    assert!(!markdown.contains("[1:1]"), "{markdown}");
    assert!(
        links.into_references().is_empty(),
        "source links need no expression queries"
    );
}

#[test]
fn definitions_are_outside_code_and_use_selection_range_with_safe_labels() {
    let goals = Goals {
        tactic: parse_tactic(
            json!({"goals": [{"hyps": [], "type": expr("nat", "Nat[`x`]")}]}),
            true,
        )
        .unwrap(),
        ..Goals::default()
    };
    let definitions = HashMap::from([("p:nat".into(), vec![serde_json::from_value(json!({
        "targetUri": "file:///tmp/project/Library%20%28x%29.lean",
        "targetRange": {"start": {"line": 2, "character": 0}, "end": {"line": 14, "character": 0}},
        "targetSelectionRange": {"start": {"line": 8, "character": 6}, "end": {"line": 8, "character": 9}}
    })).unwrap()])]);
    let buffers = SourceBuffers::new();
    let mut links = Links::new(
        URI,
        Path::new("/tmp/project/.lake/InfoView.md"),
        &buffers,
        &definitions,
    );
    let markdown = render(&view(&goals, &GoalFilters::default()), &mut links);
    assert!(markdown.contains("```lean\n⊢ Nat[`x`]\n```\n\nDefinitions: [Nat\\[\\`x\\`\\]](../Library%20%28x%29.lean#L9)"), "{markdown}");
    assert!(!markdown.contains("#L3"), "{markdown}");
    assert_eq!(links.into_references(), vec![json!({"p":"nat"})]);
}

#[test]
fn definition_collection_obeys_context_filters() {
    let goals = Goals {
        tactic: parse_tactic(json!({"goals": [{
            "hyps": [
                {"names": ["h"], "type": expr("visible", "Visible"), "val": expr("value", "value")},
                {"names": ["inst"], "isInstance": true, "type": expr("instance", "Instance")},
                {"names": ["A"], "isType": true, "type": expr("type", "Type")},
                {"names": ["x✝"], "type": expr("inaccessible", "Inaccessible")},
                {"names": ["[anonymous]"], "type": expr("anonymous", "Anonymous")}
            ], "type": expr("target", "Target")
        }]}), true).unwrap(),
        ..Goals::default()
    };
    let filters = GoalFilters {
        show_instances: false,
        show_types: false,
        show_inaccessible: false,
        show_let_values: false,
    };
    let definitions = Definitions::new();
    let buffers = SourceBuffers::new();
    let mut links = Links::new(
        URI,
        Path::new("/tmp/project/.lake/InfoView.md"),
        &buffers,
        &definitions,
    );
    render(&view(&goals, &filters), &mut links);
    assert_eq!(
        links.into_references(),
        vec![json!({"p":"target"}), json!({"p":"visible"})]
    );
}

#[test]
fn large_context_cannot_displace_target_or_exceed_query_budget() {
    let hyps: Vec<_> = (0..100)
        .map(|index| {
            json!({
                "names": [format!("h{index}")], "type": expr(&format!("h{index}"), "Hypothesis")
            })
        })
        .collect();
    let goals = Goals {
        tactic: parse_tactic(
            json!({"goals": [{"hyps": hyps, "type": expr("target", "Target")}]}),
            true,
        )
        .unwrap(),
        ..Goals::default()
    };
    let definitions = Definitions::new();
    let buffers = SourceBuffers::new();
    let mut links = Links::new(
        URI,
        Path::new("/tmp/project/.lake/InfoView.md"),
        &buffers,
        &definitions,
    );
    let markdown = render(&view(&goals, &GoalFilters::default()), &mut links);
    assert!(
        markdown.contains("h99 : Hypothesis"),
        "all context text must remain visible"
    );
    assert!(markdown.contains("limited to 32"), "{markdown}");
    let references = links.into_references();
    assert_eq!(references.len(), MAX_REFERENCES);
    assert_eq!(references[0], json!({"p":"target"}));
}
