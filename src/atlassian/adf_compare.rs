//! Compares ADF documents by what they say rather than by how they are
//! spelled.
//!
//! A document read from a server and the same document converted back from
//! JFM differ in details that carry no content: attributes the server fills in
//! (keys starting with `__`, an empty `localId`, a hard break's `text: "\n"`),
//! `null` attributes, empty `attrs`, `marks` or `content`, the order of marks,
//! and where a run of text is split into text nodes. [`same_document`] ignores
//! all of these, so a write can leave out a body that would not change.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Whether `a` and `b` hold the same content. `None`, like a JSON `null`,
/// stands for a field with no document and counts as an empty one.
pub fn same_document(a: Option<&Value>, b: Option<&Value>) -> bool {
    normalize_document(a) == normalize_document(b)
}

/// `doc` with everything that carries no content taken out.
fn normalize_document(doc: Option<&Value>) -> Value {
    match doc {
        None | Some(Value::Null) => normalize(&serde_json::json!({
            "type": "doc",
            "version": 1,
            "content": [],
        })),
        Some(doc) => normalize(doc),
    }
}

/// `value` normalized as [`same_document`] describes. Object keys come out
/// sorted, so that marks can be ordered by their serialization.
fn normalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(normalize).collect()),
        Value::Object(map) => normalize_object(map),
        other => other.clone(),
    }
}

/// Normalizes one object: a node, a mark, or a value held in an attribute.
fn normalize_object(map: &Map<String, Value>) -> Value {
    let node_type = map.get("type").and_then(Value::as_str);
    let mut out = BTreeMap::new();
    for (key, value) in map {
        if key.starts_with("__") {
            continue;
        }
        let value = match (key.as_str(), value) {
            ("attrs", Value::Object(attrs)) => {
                let attrs = normalize_attrs(node_type, attrs);
                if attrs.is_empty() {
                    continue;
                }
                Value::Object(attrs)
            }
            ("marks", Value::Array(marks)) => {
                let mut marks: Vec<Value> = marks.iter().map(normalize).collect();
                if marks.is_empty() {
                    continue;
                }
                marks.sort_by_cached_key(Value::to_string);
                Value::Array(marks)
            }
            ("content", Value::Array(content)) => {
                let content = merge_text(content.iter().map(normalize));
                if content.is_empty() {
                    continue;
                }
                Value::Array(content)
            }
            _ => normalize(value),
        };
        out.insert(key.clone(), value);
    }
    Value::Object(out.into_iter().collect())
}

/// The attributes of a node or mark of type `node_type`, less those that
/// carry no content.
fn normalize_attrs(node_type: Option<&str>, attrs: &Map<String, Value>) -> Map<String, Value> {
    let mut out = BTreeMap::new();
    for (key, value) in attrs {
        let assigned = key.starts_with("__")
            || value.is_null()
            || (key == "localId" && value.as_str() == Some(""))
            || (node_type == Some("hardBreak") && key == "text" && value.as_str() == Some("\n"));
        if !assigned {
            out.insert(key.clone(), normalize(value));
        }
    }
    out.into_iter().collect()
}

/// `nodes` with each run of adjacent text nodes that differ only in their
/// text joined into one, and empty text nodes dropped.
fn merge_text(nodes: impl Iterator<Item = Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for node in nodes {
        let Some(text) = text_of(&node) else {
            out.push(node);
            continue;
        };
        if text.is_empty() {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if let Some(joined) = join_text(last, &node, text) {
                *last = joined;
                continue;
            }
        }
        out.push(node);
    }
    out
}

/// The text of a text node, or `None` for any other node.
fn text_of(node: &Value) -> Option<&str> {
    if node.get("type")? != "text" {
        return None;
    }
    node.get("text")?.as_str()
}

/// `previous` with `text` appended, when it is a text node that differs from
/// `node` only in its text.
fn join_text(previous: &Value, node: &Value, text: &str) -> Option<Value> {
    let before = text_of(previous)?;
    let (Value::Object(previous), Value::Object(node)) = (previous, node) else {
        return None;
    };
    let same_rest = previous.len() == node.len()
        && previous
            .iter()
            .all(|(key, value)| key == "text" || node.get(key) == Some(value));
    if !same_rest {
        return None;
    }
    let mut joined = previous.clone();
    joined.insert("text".to_string(), Value::String(format!("{before}{text}")));
    Some(Value::Object(joined))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(content: Value) -> Value {
        json!({"type": "doc", "version": 1, "content": content})
    }

    fn para(content: Value) -> Value {
        json!({"type": "paragraph", "content": content})
    }

    fn same(a: &Value, b: &Value) -> bool {
        same_document(Some(a), Some(b))
    }

    #[test]
    fn a_document_is_the_same_as_itself() {
        let d = doc(json!([para(json!([{"type": "text", "text": "hi"}]))]));
        assert!(same(&d, &d));
    }

    #[test]
    fn no_document_is_the_same_as_an_empty_one() {
        let empty = doc(json!([]));
        assert!(same_document(None, Some(&empty)));
        assert!(same_document(Some(&Value::Null), Some(&empty)));
        assert!(same_document(Some(&empty), None));
        assert!(same_document(None, None));
        assert!(same_document(
            None,
            Some(&json!({"type": "doc", "version": 1}))
        ));
    }

    #[test]
    fn no_document_differs_from_one_with_content() {
        let d = doc(json!([para(json!([{"type": "text", "text": "hi"}]))]));
        assert!(!same_document(None, Some(&d)));
        assert!(!same_document(Some(&d), Some(&Value::Null)));
    }

    #[test]
    fn server_assigned_attributes_are_ignored() {
        let server = doc(json!([
            {"type": "taskList", "attrs": {"localId": ""}, "content": [
                {"type": "taskItem", "attrs": {"localId": "", "state": "TODO"},
                 "content": [{"type": "text", "text": "task"}]}
            ]},
            para(json!([
                {"type": "status", "attrs": {"color": "blue", "localId": "", "text": "S"}},
                {"type": "hardBreak", "attrs": {"text": "\n"}},
                {"type": "text", "text": "x"}
            ])),
            {"type": "panel", "attrs": {"panelType": "info", "__meta": {"a": 1}},
             "__server": true, "content": [para(json!([{"type": "text", "text": "p"}]))]}
        ]));
        let written = doc(json!([
            {"type": "taskList", "attrs": {"localId": null}, "content": [
                {"type": "taskItem", "attrs": {"state": "TODO"},
                 "content": [{"type": "text", "text": "task"}]}
            ]},
            para(json!([
                {"type": "status", "attrs": {"color": "blue", "text": "S"}},
                {"type": "hardBreak"},
                {"type": "text", "text": "x"}
            ])),
            {"type": "panel", "attrs": {"panelType": "info"},
             "content": [para(json!([{"type": "text", "text": "p"}]))]}
        ]));
        assert!(same(&server, &written));
    }

    #[test]
    fn empty_attrs_marks_and_content_are_ignored() {
        let a = doc(json!([
            {"type": "table", "attrs": {}, "content": [
                {"type": "tableRow", "content": [
                    {"type": "tableCell", "attrs": {}, "content": [para(json!([]))]}
                ]}
            ]},
            para(json!([{"type": "text", "text": "t", "marks": []}]))
        ]));
        let b = doc(json!([
            {"type": "table", "content": [
                {"type": "tableRow", "content": [
                    {"type": "tableCell", "content": [{"type": "paragraph"}]}
                ]}
            ]},
            para(json!([{"type": "text", "text": "t"}]))
        ]));
        assert!(same(&a, &b));
    }

    #[test]
    fn mark_order_and_key_order_are_ignored() {
        let a = doc(json!([para(
            json!([{"type": "text", "text": "t", "marks": [
                {"type": "strong"},
                {"type": "link", "attrs": {"href": "https://example.com", "title": "x"}}
            ]}])
        )]));
        let b = doc(json!([para(json!([{"marks": [
            {"attrs": {"title": "x", "href": "https://example.com"}, "type": "link"},
            {"type": "strong"}
        ], "text": "t", "type": "text"}]))]));
        assert!(same(&a, &b));
    }

    #[test]
    fn split_text_is_the_same_as_joined_text() {
        let a = doc(json!([para(json!([
            {"type": "text", "text": "one "},
            {"type": "text", "text": ""},
            {"type": "text", "text": "two"},
            {"type": "text", "text": " bold", "marks": [{"type": "strong"}]},
            {"type": "text", "text": "er", "marks": [{"type": "strong"}]}
        ]))]));
        let b = doc(json!([para(json!([
            {"type": "text", "text": "one two"},
            {"type": "text", "text": " bolder", "marks": [{"type": "strong"}]}
        ]))]));
        assert!(same(&a, &b));
    }

    #[test]
    fn text_with_other_marks_is_not_joined() {
        let a = doc(json!([para(json!([
            {"type": "text", "text": "a"},
            {"type": "text", "text": "b", "marks": [{"type": "em"}]}
        ]))]));
        let b = doc(json!([para(json!([{"type": "text", "text": "ab"}]))]));
        assert!(!same(&a, &b));
    }

    #[test]
    fn real_differences_are_found() {
        let base = doc(json!([para(json!([{"type": "text", "text": "hi"}]))]));
        let cases = [
            doc(json!([para(json!([{"type": "text", "text": "hello"}]))])),
            doc(json!([para(
                json!([{"type": "text", "text": "hi", "marks": [{"type": "strong"}]}])
            )])),
            doc(json!([{"type": "heading", "attrs": {"level": 1},
                        "content": [{"type": "text", "text": "hi"}]}])),
            doc(json!([
                para(json!([{"type": "text", "text": "hi"}])),
                {"type": "rule"}
            ])),
            doc(json!([])),
        ];
        for case in &cases {
            assert!(!same(&base, case), "{case}");
        }
    }

    #[test]
    fn attribute_values_are_compared() {
        let with = |attrs: Value| doc(json!([{"type": "panel", "attrs": attrs, "content": []}]));
        assert!(!same(
            &with(json!({"panelType": "info"})),
            &with(json!({"panelType": "note"}))
        ));
        // A localId the server keeps is part of the document.
        assert!(!same(
            &with(json!({"panelType": "info", "localId": "a1"})),
            &with(json!({"panelType": "info", "localId": "b2"}))
        ));
        // A hard break's text is only dropped from a hard break.
        let status = |text: &str| {
            doc(json!([para(
                json!([{"type": "status", "attrs": {"text": text}}])
            )]))
        };
        assert!(!same(&status("\n"), &status("x")));
        let hard_break = |text: &str| {
            doc(json!([para(
                json!([{"type": "hardBreak", "attrs": {"text": text}}])
            )]))
        };
        assert!(!same(&hard_break("x"), &hard_break("\n")));
    }

    #[test]
    fn values_held_in_attributes_are_normalized_too() {
        let a = doc(json!([{"type": "extension", "attrs": {
            "extensionKey": "k",
            "parameters": {"__server": 1, "b": 2, "a": null}
        }}]));
        let b = doc(json!([{"type": "extension", "attrs": {
            "extensionKey": "k",
            "parameters": {"b": 2, "a": null}
        }}]));
        assert!(same(&a, &b));
        assert_eq!(normalize(&json!([1, "x"])), json!([1, "x"]));
    }
}
