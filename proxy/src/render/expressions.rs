//! Finds expressions in the same visible tagged-text branches as message rendering.
//!
//! Text is visited once and accumulated in a bounded buffer. Tags record their
//! starting offset, then take a short label after their children have been seen;
//! this gives leaf expressions priority without repeatedly rendering subtrees.

use crate::infoview::TaggedText;
use crate::navigation::reference_key;
use serde_json::Value;
use std::collections::HashSet;

const MAX_DEPTH: usize = 32;
const MAX_NODES: usize = 2_048;
const MAX_CHARS: usize = 65_536;
const MAX_EXPRESSIONS: usize = 32;
const MAX_LABEL: usize = 80;
const MAX_INDENT: u64 = 80;

#[derive(Clone, Debug)]
pub struct Expression {
    pub info: Value,
    pub label: String,
}

#[cfg(test)]
pub fn collect(text: &TaggedText) -> Vec<Expression> {
    collect_many(std::iter::once(text))
}

/// Collect a displayed block with one shared traversal and reference budget.
/// Callers can put the goal before its hypotheses to reserve priority for it.
pub fn collect_many<'a>(texts: impl IntoIterator<Item = &'a TaggedText>) -> Vec<Expression> {
    let mut collector = Collector::new();
    for text in texts {
        if collector.full() {
            break;
        }
        collector.tagged(text, 0);
    }
    collector.expressions
}

struct Collector {
    text: String,
    nodes: usize,
    characters: usize,
    expressions: Vec<Expression>,
    seen: HashSet<String>,
}

impl Collector {
    fn new() -> Self {
        Self {
            text: String::new(),
            nodes: MAX_NODES,
            characters: MAX_CHARS,
            expressions: Vec::new(),
            seen: HashSet::new(),
        }
    }

    fn full(&self) -> bool {
        self.nodes == 0 || self.characters == 0 || self.expressions.len() == MAX_EXPRESSIONS
    }

    fn enter(&mut self, depth: usize) -> bool {
        if self.full() {
            return false;
        }
        self.nodes -= 1;
        depth <= MAX_DEPTH
    }

    fn write(&mut self, text: &str) {
        // Count input characters, including collapsed whitespace, so a long
        // invisible prefix cannot bypass the work or output budgets.
        for character in text.chars().take(self.characters) {
            self.characters -= 1;
            if character.is_whitespace() {
                if !self.text.ends_with(' ') {
                    self.text.push(' ');
                }
            } else {
                self.text.push(character);
            }
        }
    }

    fn expression(&mut self, metadata: &Value, start: usize) {
        if self.expressions.len() == MAX_EXPRESSIONS {
            return;
        }
        let Some(info) = metadata.get("info") else {
            return;
        };
        let Some(key) = reference_key(info) else {
            return;
        };
        if self.seen.contains(&key) {
            return;
        }
        // The accumulated buffer has at most one consecutive space, so trimming
        // is constant work and taking a label inspects at most 81 characters.
        let mut characters = self.text[start..].trim_matches(' ').chars();
        let mut label: String = characters.by_ref().take(MAX_LABEL).collect();
        if label.is_empty() {
            return;
        }
        if characters.next().is_some() {
            label.pop();
            label.push('…');
        }
        self.seen.insert(key);
        self.expressions.push(Expression {
            info: info.clone(),
            label,
        });
    }

    fn tagged(&mut self, tagged: &TaggedText, depth: usize) {
        if !self.enter(depth) {
            return;
        }
        match tagged {
            TaggedText::Text { text } => self.write(text),
            TaggedText::Append { append } => {
                for part in append {
                    self.tagged(part, depth + 1);
                    if self.full() {
                        break;
                    }
                }
            }
            TaggedText::Tag {
                tag: (metadata, body),
            } => {
                let start = self.text.len();
                if !self.embed(metadata, depth + 1) {
                    self.tagged(body, depth + 1);
                }
                self.expression(metadata, start);
            }
        }
    }

    /// Message embeds retain their nested TaggedText as JSON. Traverse only the
    /// visible shape instead of decoding, cloning, or scanning arbitrary fields.
    fn value(&mut self, value: &Value, depth: usize) {
        if !self.enter(depth) {
            return;
        }
        if let Some(text) = value.get("text").and_then(Value::as_str) {
            self.write(text);
        } else if let Some(parts) = value.get("append").and_then(Value::as_array) {
            for part in parts {
                self.value(part, depth + 1);
                if self.full() {
                    break;
                }
            }
        } else if let Some(tag) = value.get("tag").and_then(Value::as_array)
            && let [metadata, body] = tag.as_slice()
        {
            let start = self.text.len();
            if !self.embed(metadata, depth + 1) {
                self.value(body, depth + 1);
            }
            self.expression(metadata, start);
        }
    }

    fn embed(&mut self, metadata: &Value, depth: usize) -> bool {
        if let Some(expression) = metadata.get("expr") {
            self.value(expression, depth);
        } else if let Some(goal) = metadata.get("goal") {
            self.goal(goal, depth);
        } else if let Some(widget) = metadata.get("widget") {
            if let Some(alternative) = widget.get("alt") {
                self.value(alternative, depth);
            } else {
                self.write("[widget has no text alternative]");
            }
        } else if let Some(trace) = metadata.get("trace") {
            self.trace(trace, depth);
        } else {
            return false;
        }
        true
    }

    fn goal(&mut self, goal: &Value, depth: usize) {
        if !self.enter(depth) {
            return;
        }
        if let Some(name) = goal.get("userName").and_then(Value::as_str)
            && !name.is_empty()
        {
            self.write("case ");
            self.write(name);
            self.write("\n");
        }
        if let Some(hypotheses) = goal.get("hyps").and_then(Value::as_array) {
            for hypothesis in hypotheses {
                if !self.enter(depth + 1) {
                    break;
                }
                let mut any = false;
                if let Some(names) = hypothesis.get("names").and_then(Value::as_array) {
                    for name in names {
                        if !self.enter(depth + 1) {
                            break;
                        }
                        let Some(name) = name.as_str().filter(|name| *name != "[anonymous]") else {
                            continue;
                        };
                        if any {
                            self.write(" ");
                        }
                        self.write(name);
                        any = true;
                    }
                }
                if !any {
                    continue;
                }
                self.write(" : ");
                if let Some(ty) = hypothesis.get("type") {
                    self.value(ty, depth + 1);
                }
                if let Some(value) = hypothesis.get("val").filter(|value| !value.is_null()) {
                    self.write(" := ");
                    self.value(value, depth + 1);
                }
                self.write("\n");
            }
        }
        self.write(
            goal.get("goalPrefix")
                .and_then(Value::as_str)
                .unwrap_or("⊢ "),
        );
        if let Some(ty) = goal.get("type") {
            self.value(ty, depth + 1);
        }
    }

    fn trace(&mut self, trace: &Value, depth: usize) {
        if !self.enter(depth) {
            return;
        }
        if let Some(indent) = trace.get("indent").and_then(Value::as_u64) {
            for _ in 0..indent.min(MAX_INDENT) {
                self.write(" ");
            }
        }
        if let Some(class) = trace.get("cls").and_then(Value::as_str) {
            self.write("[");
            self.write(class);
            self.write("] ");
        }
        if let Some(message) = trace.get("msg") {
            self.value(message, depth + 1);
        }
        self.write("\n");
        if let Some(children) = trace.pointer("/children/strict").and_then(Value::as_array) {
            for child in children {
                self.value(child, depth + 1);
                self.write("\n");
                if self.full() {
                    break;
                }
            }
        } else if trace.pointer("/children/lazy").is_some() {
            self.write("[lazy trace children; expand in an interactive view]\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tagged(value: Value) -> TaggedText {
        serde_json::from_value(value).unwrap()
    }

    fn expr(id: &str, text: &str) -> Value {
        json!({"tag":[{"info":{"p":id}}, {"text":text}]})
    }

    fn labels(expressions: &[Expression]) -> Vec<&str> {
        expressions
            .iter()
            .map(|expression| expression.label.as_str())
            .collect()
    }

    #[test]
    fn leaf_expressions_precede_parents_and_exact_references_are_deduplicated() {
        let text = tagged(json!({"append":[
            {"tag":[{"info":{"p":"sum"}}, {"append":[
                expr("nat", "Nat"), {"text":" + "}, expr("n", "n")
            ]}]},
            expr("nat", "a different label"),
            {"tag":[{"ctx":{"p":"context"}}, {"text":"not an expression"}]},
            {"tag":[{"info":{"p":"invalid", "extra":true}}, {"text":"invalid info"}]}
        ]}));
        let expressions = collect(&text);
        assert_eq!(labels(&expressions), ["Nat", "n", "Nat + n"]);
        assert_eq!(expressions[0].info, json!({"p":"nat"}));
        assert_eq!(expressions[2].info, json!({"p":"sum"}));
    }

    #[test]
    fn metadata_only_embeds_collect_only_their_visible_branches() {
        let text = tagged(json!({"append":[
            {"tag":[{"expr":expr("expression", "f n")}, {"text":""}]},
            {"tag":[{"goal":{
                "ctx":expr("context", "hidden context"),
                "hyps":[
                    {"names":["[anonymous]"],"type":expr("hidden", "hidden hypothesis")},
                    {"names":["n", "[anonymous]"],"type":expr("hyp-type", "Nat"),
                        "val":expr("hyp-val", "Nat.zero")}
                ], "type":expr("goal", "P n")
            }}, {"text":""}]},
            {"tag":[{"widget":{
                "wi":{"props":expr("props", "hidden widget properties")},
                "alt":expr("alternative", "fallback")
            }}, {"text":""}]},
            {"tag":[{"trace":{
                "msg":expr("trace", "search"),
                "children":{"strict":[expr("child", "strict child"),
                    {"tag":[{"trace":{"msg":expr("nested", "nested search"),
                        "children":{"lazy":expr("lazy", "not fetched")}}}, {"text":""}]}]}
            }}, {"text":""}]}
        ]}));
        assert_eq!(
            labels(&collect(&text)),
            [
                "f n",
                "Nat",
                "Nat.zero",
                "P n",
                "fallback",
                "search",
                "strict child",
                "nested search"
            ]
        );
    }

    #[test]
    fn unknown_tags_keep_their_body_but_empty_labels_do_not_reserve_references() {
        let text = tagged(json!({"append":[
            expr("same", "\n \t"),
            {"tag":[{"future":{"info":{"p":"unknown"}}}, expr("same", " visible\n  body ")]},
            {"tag":[{"info":{"__rpcref":"old-format"}}, {"text":"legacy"}]}
        ]}));
        assert_eq!(labels(&collect(&text)), ["visible body", "legacy"]);
    }

    #[test]
    fn labels_are_unicode_safe_and_bounded_in_characters() {
        let text = tagged(expr("long", &format!("\n{}\tend", "𝒳".repeat(100))));
        let expressions = collect(&text);
        assert_eq!(expressions[0].label.chars().count(), MAX_LABEL);
        assert_eq!(
            expressions[0].label,
            format!("{}…", "𝒳".repeat(MAX_LABEL - 1))
        );
    }

    #[test]
    fn expression_node_depth_and_raw_character_budgets_bound_work() {
        let many = tagged(json!({"append":(0..MAX_EXPRESSIONS + 10)
            .map(|id| expr(&id.to_string(), "x")).collect::<Vec<_>>()}));
        assert_eq!(collect(&many).len(), MAX_EXPRESSIONS);

        let mut deep = expr("deep", "not visited");
        for _ in 0..MAX_DEPTH + 10 {
            deep = json!({"append":[deep]});
        }
        assert!(collect(&tagged(deep)).is_empty());

        let wide = tagged(json!({"append":(0..MAX_NODES + 10)
            .map(|_| json!({"text":""})).chain([expr("late", "not visited")]).collect::<Vec<_>>()}));
        assert!(collect(&wide).is_empty());

        let whitespace = tagged(json!({"append":[
            {"text":" ".repeat(MAX_CHARS)}, expr("late", "not visited")
        ]}));
        let mut collector = Collector::new();
        collector.tagged(&whitespace, 0);
        assert_eq!(collector.characters, 0);
        assert_eq!(collector.text, " ");
        assert!(collector.expressions.is_empty());

        // Finishing exactly at the character budget still allows the enclosing
        // tag to name the visible expression without reading another subtree.
        let exact = tagged(expr("exact", &"α".repeat(MAX_CHARS)));
        assert_eq!(collect(&exact).len(), 1);
    }

    #[test]
    fn invalid_embedded_hypothesis_names_cannot_bypass_the_node_budget() {
        let text = tagged(json!({"tag":[{"goal":{
            "hyps":[{"names":vec![Value::Null;MAX_NODES + 10], "type":expr("hidden", "hidden")}],
            "type":expr("late", "not visited")
        }}, {"text":""}]}));
        assert!(collect(&text).is_empty());
    }

    #[test]
    fn multiple_texts_share_reference_node_and_raw_character_budgets() {
        let goal = tagged(expr("goal", "target"));
        let contexts: Vec<_> = (0..MAX_EXPRESSIONS + 20)
            .map(|id| tagged(expr(&id.to_string(), "hypothesis")))
            .collect();
        let expressions = collect_many(
            std::iter::once(&goal)
                .chain(std::iter::repeat_n(&goal, 10))
                .chain(contexts.iter()),
        );
        assert_eq!(expressions.len(), MAX_EXPRESSIONS);
        assert_eq!(expressions[0].label, "target");
        assert_eq!(expressions[1].info, json!({"p":"0"}));

        let empty: Vec<_> = (0..MAX_NODES)
            .map(|_| TaggedText::Text {
                text: String::new(),
            })
            .collect();
        assert!(collect_many(empty.iter().chain([&goal])).is_empty());

        let whitespace = TaggedText::Text {
            text: " ".repeat(MAX_CHARS / 2),
        };
        assert!(collect_many([&whitespace, &whitespace, &goal]).is_empty());
    }
}
