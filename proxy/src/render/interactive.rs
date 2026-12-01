//! Text rendering for Lean's structured messages, including metadata-only embeds.
//!
//! A message tag often has an empty body: the expression, goal or trace lives in
//! the tag payload. Traversing only the body silently loses that information.

use crate::infoview::TaggedText;
use serde_json::Value;

const MAX_DEPTH: usize = 32;
const MAX_NODES: usize = 2_048;
const MAX_CHARS: usize = 65_536;
const MAX_INDENT: u64 = 80;

pub fn message(message: &TaggedText) -> String {
    let mut renderer = Renderer {
        out: String::new(),
        nodes: MAX_NODES,
        characters: MAX_CHARS,
        truncated: false,
    };
    renderer.tagged(message, 0);
    if renderer.truncated {
        renderer.out.push_str("\n… (message truncated)\n");
    }
    renderer.out
}

struct Renderer {
    out: String,
    nodes: usize,
    characters: usize,
    truncated: bool,
}

impl Renderer {
    fn enter(&mut self, depth: usize) -> bool {
        if self.nodes == 0 || self.characters == 0 {
            self.truncated = true;
            return false;
        }
        self.nodes -= 1;
        if depth > MAX_DEPTH {
            self.truncated = true;
            return false;
        }
        true
    }

    fn write(&mut self, text: &str) {
        let mut characters = text.char_indices();
        let mut count = 0;
        let mut end = text.len();
        for _ in 0..self.characters {
            if characters.next().is_none() {
                break;
            }
            count += 1;
        }
        if let Some((index, _)) = characters.next() {
            end = index;
            self.truncated = true;
        }
        self.out.push_str(&text[..end]);
        self.characters -= count;
    }

    fn newline(&mut self) {
        if !self.out.ends_with('\n') {
            self.write("\n");
        }
    }

    fn tagged(&mut self, tagged: &TaggedText, depth: usize) {
        if !self.enter(depth) {
            return;
        }
        match tagged {
            TaggedText::Text { text } => self.write(text),
            TaggedText::Append { append } => {
                for (index, part) in append.iter().enumerate() {
                    self.tagged(part, depth + 1);
                    if self.nodes == 0 || self.characters == 0 {
                        self.truncated |= index + 1 < append.len();
                        break;
                    }
                }
            }
            TaggedText::Tag { tag: (embed, body) } => {
                if !self.embed(embed, depth + 1) {
                    self.tagged(body, depth + 1);
                }
            }
        }
    }

    /// Nested TaggedText inside a metadata payload is retained as JSON. Read it
    /// in place so a large trace does not need cloning or a second recursive parse.
    fn value(&mut self, value: &Value, depth: usize) {
        if !self.enter(depth) {
            return;
        }
        if let Some(text) = value.get("text").and_then(Value::as_str) {
            self.write(text);
        } else if let Some(parts) = value.get("append").and_then(Value::as_array) {
            for (index, part) in parts.iter().enumerate() {
                self.value(part, depth + 1);
                if self.nodes == 0 || self.characters == 0 {
                    self.truncated |= index + 1 < parts.len();
                    break;
                }
            }
        } else if let Some(tag) = value.get("tag").and_then(Value::as_array)
            && let [embed, body] = tag.as_slice()
            && !self.embed(embed, depth + 1)
        {
            self.value(body, depth + 1);
        }
    }

    fn embed(&mut self, embed: &Value, depth: usize) -> bool {
        if let Some(expression) = embed.get("expr") {
            self.value(expression, depth);
        } else if let Some(goal) = embed.get("goal") {
            self.goal(goal, depth);
        } else if let Some(widget) = embed.get("widget") {
            if let Some(alternative) = widget.get("alt") {
                self.value(alternative, depth);
            } else {
                self.write("[widget has no text alternative]");
            }
        } else if let Some(trace) = embed.get("trace") {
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
            self.newline();
        }
        if let Some(hypotheses) = goal.get("hyps").and_then(Value::as_array) {
            for hypothesis in hypotheses {
                if !self.enter(depth + 1) {
                    break;
                }
                let mut any = false;
                if let Some(names) = hypothesis.get("names").and_then(Value::as_array) {
                    for name in names.iter().filter_map(Value::as_str) {
                        if !self.enter(depth + 1) {
                            break;
                        }
                        if name == "[anonymous]" {
                            continue;
                        }
                        if any {
                            self.write(" ");
                        }
                        self.write(name);
                        any = true;
                        if self.characters == 0 {
                            break;
                        }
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
                self.newline();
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
        self.newline();
        if let Some(children) = trace.pointer("/children/strict").and_then(Value::as_array) {
            for (index, child) in children.iter().enumerate() {
                self.value(child, depth + 1);
                self.newline();
                if self.nodes == 0 || self.characters == 0 {
                    self.truncated |= index + 1 < children.len();
                    break;
                }
            }
        } else if trace.pointer("/children/lazy").is_some() {
            self.write("[lazy trace children; expand in an interactive view]");
            self.newline();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(value: Value) -> String {
        message(&serde_json::from_value(value).unwrap())
    }

    #[test]
    fn metadata_only_expression_goal_and_widget_are_not_lost() {
        let rendered = text(json!({"append": [
            {"text": "expression: "},
            {"tag": [{"expr": {"tag": [{"info": {"p": "1"}}, {"text": "Nat.succ n"}]}}, {"text": ""}]},
            {"text": "\ngoal:\n"},
            {"tag": [{"goal": {"userName": "lhs", "hyps": [
                {"names": ["n", "[anonymous]"], "type": {"text": "Nat"}, "val": {"text": "1"}}
            ], "goalPrefix": "∣ ", "type": {"text": "f n"}}}, {"text": ""}]},
            {"text": "\nwidget: "},
            {"tag": [{"widget": {"wi": {"props": {}, "javascriptHash": "42"}, "alt": {"text": "fallback text"}}}, {"text": ""}]}
        ]}));
        assert_eq!(
            rendered,
            "expression: Nat.succ n\ngoal:\ncase lhs\nn : Nat := 1\n∣ f n\nwidget: fallback text"
        );
    }

    #[test]
    fn strict_trace_children_render_and_lazy_children_are_not_evaluated() {
        let rendered = text(json!({"tag": [{"trace": {
            "indent": 0, "cls": "Meta.synthInstance", "msg": {"text": "search"}, "collapsed": true,
            "children": {"strict": [
                {"text": "first child"},
                {"tag": [{"trace": {"indent": 2, "cls": "nested", "msg": {"text": "deferred"}, "collapsed": false,
                    "children": {"lazy": {"__rpcref": "42"}}}}, {"text": ""}]}
            ]}
        }}, {"text": ""}]}));
        assert!(
            rendered.contains("[Meta.synthInstance] search\nfirst child\n  [nested] deferred\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("[lazy trace children; expand in an interactive view]"),
            "{rendered}"
        );
        assert!(!rendered.contains("42"), "{rendered}");
    }

    #[test]
    fn unknown_tags_preserve_their_text_body() {
        assert_eq!(
            text(json!({"tag": [{"future": {"p": "1"}}, {"text": "compatible body"}]})),
            "compatible body"
        );
    }

    #[test]
    fn character_node_depth_and_indentation_limits_bound_output() {
        let huge = text(json!({"text": "α".repeat(MAX_CHARS + 100)}));
        assert_eq!(huge.matches('α').count(), MAX_CHARS);
        assert!(huge.ends_with("… (message truncated)\n"));
        let many = text(
            json!({"append": (0..MAX_NODES + 100).map(|_| json!({"text": "x"})).collect::<Vec<_>>()}),
        );
        assert!(many.matches('x').count() < MAX_NODES);
        assert!(many.contains("message truncated"));
        let mut deep = json!({"text": "hidden"});
        for _ in 0..MAX_DEPTH + 10 {
            deep = json!({"append": [deep]});
        }
        let deep = text(deep);
        assert!(!deep.contains("hidden"));
        assert!(deep.contains("message truncated"));
        let indent = text(
            json!({"tag": [{"trace": {"indent": u64::MAX, "cls": "x", "msg": {"text": "ok"}, "children": {"strict": []}}}, {"text": ""}]}),
        );
        assert!(indent.len() < 100, "{indent}");
    }

    #[test]
    fn exact_character_budget_does_not_claim_content_was_omitted() {
        let rendered = text(json!({"append": [{"text": "x".repeat(MAX_CHARS)}]}));
        assert_eq!(rendered, "x".repeat(MAX_CHARS));
    }
}
