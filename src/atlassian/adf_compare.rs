//! Compares ADF documents by what they say rather than by how they are
//! spelled.
//!
//! A document read from a server and the same document converted back from
//! JFM differ in details that carry no content: attributes the server fills in
//! (keys starting with `__`, [`is_editor_attr`], on a node, a mark or among
//! its attributes, an empty, `null` or all-zero `localId`, a hard break's
//! `text: "\n"`, a Confluence macro's `macroParams._parentId`), `null`
//! attributes, empty `attrs`, `marks` or `content`, the order of marks and of
//! keys, and where a run of text is split into text nodes. [`same_document`]
//! and [`same_body`] ignore all of these, so a write can leave out a body that
//! would not change. Values held inside an attribute (an extension's
//! parameters) are data, and are compared as they are, apart from the order of
//! their keys.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::atlassian::adf::{is_editor_attr, AdfDocument};

/// The `localId` an editor gives a node before it has a real one.
const NIL_LOCAL_ID: &str = "00000000-0000-0000-0000-000000000000";

/// Whether `written`, a body about to be sent, holds the same content as
/// `stored`, the body as the server holds it. [`same_document`] for a body
/// that is there on both sides.
pub fn same_body(written: &AdfDocument, stored: &Value) -> bool {
    serde_json::to_value(written).is_ok_and(|written| same_document(Some(&written), Some(stored)))
}

/// Whether `a` and `b` hold the same content.
///
/// `None`, like a JSON `null`, stands for a field with no document and counts
/// as an empty one, as does a doc holding only empty paragraphs, which is how
/// an editor leaves a cleared field.
pub fn same_document(a: Option<&Value>, b: Option<&Value>) -> bool {
    normalize_document(a) == normalize_document(b)
}

/// `doc` with everything that carries no content taken out.
fn normalize_document(doc: Option<&Value>) -> Value {
    let doc = match doc {
        None | Some(Value::Null) => serde_json::json!({"type": "doc", "version": 1}),
        Some(doc) => normalize(doc),
    };
    let Value::Object(mut doc) = doc else {
        return doc;
    };
    let blank = doc
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|nodes| nodes.iter().all(is_empty_paragraph));
    if blank {
        doc.remove("content");
    }
    Value::Object(doc)
}

/// Whether a normalized node is a paragraph with nothing in it.
fn is_empty_paragraph(node: &Value) -> bool {
    node.as_object()
        .is_some_and(|map| map.len() == 1 && map.get("type") == Some(&Value::from("paragraph")))
}

/// `value`, a node or a list of nodes, normalized as [`same_document`]
/// describes. Object keys come out sorted, so that marks can be ordered by
/// their serialization.
fn normalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(normalize).collect()),
        Value::Object(map) => normalize_node(map),
        other => other.clone(),
    }
}

/// Normalizes a node or a mark. Values held in its attributes are compared as
/// they are, so data an extension keeps under a `__` key is still compared.
fn normalize_node(map: &Map<String, Value>) -> Value {
    let node_type = map.get("type").and_then(Value::as_str);
    let mut out = BTreeMap::new();
    for (key, value) in map {
        if is_editor_attr(key) || value.is_null() || (key == "localId" && is_blank(value)) {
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
            ("parameters", parameters) => without_macro_parent(parameters),
            _ => canonical(value),
        };
        out.insert(key.clone(), value);
    }
    Value::Object(out.into_iter().collect())
}

/// Whether `value` is an identifier that was never given: `null`, `""` or
/// the all-zero placeholder.
fn is_blank(value: &Value) -> bool {
    value.is_null() || matches!(value.as_str(), Some("" | NIL_LOCAL_ID))
}

/// A macro's `parameters`, canonical, without the `_parentId` Confluence
/// fills into its `macroParams` (the content that holds it).
fn without_macro_parent(parameters: &Value) -> Value {
    let mut parameters = canonical(parameters);
    if let Some(params) = parameters
        .get_mut("macroParams")
        .and_then(Value::as_object_mut)
    {
        params.remove("_parentId");
    }
    parameters
}

/// The attributes of a node or mark of type `node_type`, less those that
/// carry no content.
fn normalize_attrs(node_type: Option<&str>, attrs: &Map<String, Value>) -> Map<String, Value> {
    let mut out = BTreeMap::new();
    for (key, value) in attrs {
        let assigned = is_editor_attr(key)
            || value.is_null()
            || (key == "localId" && is_blank(value))
            || (node_type == Some("hardBreak") && key == "text" && value.as_str() == Some("\n"));
        if assigned {
            continue;
        }
        let value = if key == "parameters" {
            without_macro_parent(value)
        } else {
            canonical(value)
        };
        out.insert(key.clone(), value);
    }
    out.into_iter().collect()
}

/// `value` with the keys of every object sorted and nothing else changed.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> =
                map.iter().map(|(k, v)| (k.clone(), canonical(v))).collect();
            Value::Object(sorted.into_iter().collect())
        }
        other => other.clone(),
    }
}

/// `nodes` with each run of adjacent text nodes that differ only in their
/// text joined into one, and empty text nodes dropped.
fn merge_text(nodes: impl Iterator<Item = Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for node in nodes {
        let Some((map, text)) = text_of(&node) else {
            out.push(node);
            continue;
        };
        if text.is_empty() {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if let Some(joined) = join_text(last, map, text) {
                *last = joined;
                continue;
            }
        }
        out.push(node);
    }
    out
}

/// A text node and its text, or `None` for any other node.
fn text_of(node: &Value) -> Option<(&Map<String, Value>, &str)> {
    let map = node.as_object()?;
    if map.get("type")? != "text" {
        return None;
    }
    Some((map, map.get("text")?.as_str()?))
}

/// `previous` with `text` appended, when it is a text node that differs from
/// `node`, another, only in its text.
fn join_text(previous: &Value, node: &Map<String, Value>, text: &str) -> Option<Value> {
    let (previous, before) = text_of(previous)?;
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
    fn values_held_in_attributes_are_compared_as_they_are() {
        let extension = |parameters: Value| {
            doc(json!([{"type": "extension", "attrs": {
                "extensionKey": "k",
                "parameters": parameters
            }}]))
        };
        // Data under a `__` key inside an attribute value is content.
        assert!(!same(
            &extension(json!({"macroParams": {"__bodyContent": {"value": "old"}}})),
            &extension(json!({"macroParams": {"__bodyContent": {"value": "new"}}}))
        ));
        assert!(!same(
            &extension(json!({"b": 2, "a": null})),
            &extension(json!({"b": 2}))
        ));
        // Only the order of keys is not.
        assert!(same(
            &extension(json!({"b": 2, "a": [{"y": 1, "x": 2}]})),
            &extension(json!({"a": [{"x": 2, "y": 1}], "b": 2}))
        ));
        assert_eq!(normalize(&json!([1, "x"])), json!([1, "x"]));
    }

    #[test]
    fn the_placeholder_local_id_is_ignored() {
        let list = |attrs: Value| doc(json!([{"type": "taskList", "attrs": attrs, "content": []}]));
        assert!(same(
            &list(json!({"localId": NIL_LOCAL_ID})),
            &list(json!({}))
        ));
        let rule = |id: &str| doc(json!([{"type": "rule", "localId": id}]));
        assert!(same(&rule(NIL_LOCAL_ID), &doc(json!([{"type": "rule"}]))));
        assert!(!same(
            &rule("00000000-0000-0000-0000-000000000001"),
            &rule(NIL_LOCAL_ID)
        ));
    }

    #[test]
    fn a_macros_parent_id_is_ignored_but_its_other_parameters_are_not() {
        let in_attrs = |parent: &str, language: &str| {
            doc(
                json!([{"type": "extension", "attrs": {"extensionKey": "code", "parameters": {
                    "macroParams": {"_parentId": {"value": parent}, "language": {"value": language}}
                }}}]),
            )
        };
        assert!(same(&in_attrs("1", "rust"), &in_attrs("2", "rust")));
        assert!(!same(&in_attrs("1", "rust"), &in_attrs("1", "go")));

        let on_node = |parent: &str| {
            doc(json!([{"type": "expand", "attrs": {"title": "More"},
                "parameters": {"macroParams": {"_parentId": {"value": parent}}},
                "content": [para(json!([{"type": "text", "text": "x"}]))]}]))
        };
        assert!(same(&on_node("1"), &on_node("2")));

        // Outside `macroParams` a `_parentId` is data.
        let elsewhere = |parent: &str| {
            doc(json!([{"type": "extension", "attrs": {"parameters": {"_parentId": parent}}}]))
        };
        assert!(!same(&elsewhere("1"), &elsewhere("2")));
        // Parameters without `macroParams` are compared as they are.
        let layout = |value: &str| {
            doc(json!([{"type": "extension", "attrs": {"parameters": {"layout": value}}}]))
        };
        assert!(same(&layout("wide"), &layout("wide")));
        assert!(!same(&layout("wide"), &layout("full")));
    }

    #[test]
    fn a_null_node_member_is_ignored() {
        let a = doc(json!([{"type": "paragraph", "marks": null, "content": [
            {"type": "text", "text": "x", "attrs": null}
        ]}]));
        assert!(same(
            &a,
            &doc(json!([para(json!([{"type": "text", "text": "x"}]))]))
        ));
    }

    #[test]
    fn same_body_compares_a_written_body_with_a_stored_one() {
        let stored = doc(json!([
            {"type": "paragraph", "attrs": {"localId": ""},
             "content": [{"type": "text", "text": "x"}]}
        ]));
        let written: AdfDocument =
            serde_json::from_value(doc(json!([para(json!([{"type": "text", "text": "x"}]))])))
                .unwrap();
        assert!(same_body(&written, &stored));
        let other: AdfDocument =
            serde_json::from_value(doc(json!([para(json!([{"type": "text", "text": "y"}]))])))
                .unwrap();
        assert!(!same_body(&other, &stored));
    }

    #[test]
    fn an_empty_node_level_local_id_is_ignored() {
        let a = doc(json!([{"type": "rule", "localId": ""}, {"type": "rule", "localId": null}]));
        let b = doc(json!([{"type": "rule"}, {"type": "rule"}]));
        assert!(same(&a, &b));
        let c = doc(json!([{"type": "rule", "localId": "r1"}, {"type": "rule"}]));
        assert!(!same(&c, &b));
    }

    #[test]
    fn a_doc_of_empty_paragraphs_is_empty() {
        let blank = doc(json!([{"type": "paragraph"}, {"type": "paragraph", "content": []}]));
        assert!(same_document(None, Some(&blank)));
        assert!(same(&doc(json!([])), &blank));
        // A paragraph with something in it is not blank.
        let filled = doc(json!([
            {"type": "paragraph"},
            para(json!([{"type": "text", "text": "x"}]))
        ]));
        assert!(!same_document(None, Some(&filled)));
        // Empty paragraphs among other content are compared.
        let spaced = doc(json!([
            para(json!([{"type": "text", "text": "x"}])),
            {"type": "paragraph"}
        ]));
        assert!(!same(
            &spaced,
            &doc(json!([para(json!([{"type": "text", "text": "x"}]))]))
        ));
    }

    #[test]
    fn something_other_than_a_document_is_compared_as_it_is() {
        assert!(same(&json!("text"), &json!("text")));
        assert!(!same(&json!("text"), &json!("other")));
    }

    /// The cases of the Confluence write's comparison (rust-works/jiraiya#487),
    /// kept from its own module when the two comparisons were merged.
    mod confluence_write {
        use super::super::*;
        use serde_json::json;

        fn doc(content: Value) -> Value {
            json!({"version": 1, "type": "doc", "content": content})
        }

        fn adf(value: &Value) -> AdfDocument {
            serde_json::from_value(value.clone()).unwrap()
        }

        fn paragraph(text: &str) -> Value {
            json!({"type": "paragraph", "content": [{"type": "text", "text": text}]})
        }

        #[test]
        fn the_same_document_is_the_same_body() {
            let stored = doc(json!([paragraph("Hello")]));
            assert!(same_body(&adf(&stored), &stored));
        }

        #[test]
        fn a_document_read_from_markdown_matches_its_own_adf() {
            let written = crate::atlassian::convert::markdown_to_adf(
                "# Title\n\nSome **bold** and a [link](https://example.com).\n",
            )
            .unwrap();
            let stored = serde_json::to_value(&written).unwrap();
            assert!(same_body(&written, &stored));
        }

        #[test]
        fn changed_text_is_a_change() {
            let stored = doc(json!([paragraph("Hello")]));
            let written = doc(json!([paragraph("Hello!")]));
            assert!(!same_body(&adf(&written), &stored));
        }

        #[test]
        fn an_added_block_is_a_change() {
            let stored = doc(json!([paragraph("Hello")]));
            let written = doc(json!([paragraph("Hello"), paragraph("More")]));
            assert!(!same_body(&adf(&written), &stored));
        }

        #[test]
        fn a_changed_attribute_is_a_change() {
            let heading = |level: u8| {
                json!({"type": "heading", "attrs": {"level": level},
                       "content": [{"type": "text", "text": "Title"}]})
            };
            let stored = doc(json!([heading(1)]));
            let written = doc(json!([heading(2)]));
            assert!(!same_body(&adf(&written), &stored));
        }

        #[test]
        fn an_added_mark_is_a_change() {
            let stored = doc(json!([paragraph("Hello")]));
            let written = doc(json!([{"type": "paragraph", "content": [
                {"type": "text", "text": "Hello", "marks": [{"type": "strong"}]}
            ]}]));
            assert!(!same_body(&adf(&written), &stored));
        }

        #[test]
        fn a_changed_local_id_is_a_change() {
            let table =
                |id: &str| json!({"type": "table", "attrs": {"localId": id}, "content": []});
            let stored = doc(json!([table("a")]));
            let written = doc(json!([table("b")]));
            assert!(!same_body(&adf(&written), &stored));
        }

        #[test]
        fn an_empty_or_null_local_id_is_set_aside() {
            let item = |local_id: Value| {
                json!({"type": "paragraph", "attrs": {"localId": local_id},
                       "content": [{"type": "text", "text": "Hi"}]})
            };
            let stored = doc(json!([item(Value::Null)]));
            let written = doc(json!([item(json!(""))]));
            assert!(same_body(&adf(&written), &stored));
            assert!(same_body(&adf(&doc(json!([paragraph("Hi")]))), &stored));
        }

        #[test]
        fn editor_attributes_are_set_aside() {
            let media = |attrs: Value| json!({"type": "mediaSingle", "content": [{"type": "media", "attrs": attrs}]});
            let stored = doc(json!([media(json!({
                "id": "abc", "type": "file", "collection": "c",
                "__fileName": "a.png", "__fileSize": 10
            }))]));
            let written = doc(json!([media(
                json!({"id": "abc", "type": "file", "collection": "c"})
            )]));
            assert!(same_body(&adf(&written), &stored));
        }

        #[test]
        fn a_macros_parent_id_is_set_aside_but_its_other_parameters_are_not() {
            let toc = |params: Value| {
                json!({"type": "extension", "attrs": {
                    "extensionKey": "toc",
                    "parameters": {"macroParams": params}
                }})
            };
            let stored = doc(json!([toc(json!({
                "_parentId": {"value": "111"}, "maxLevel": {"value": "2"}
            }))]));
            let written = doc(json!([toc(json!({
                "_parentId": {"value": "222"}, "maxLevel": {"value": "2"}
            }))]));
            assert!(same_body(&adf(&written), &stored));

            let changed = doc(json!([toc(json!({"maxLevel": {"value": "3"}}))]));
            assert!(!same_body(&adf(&changed), &stored));
        }

        #[test]
        fn a_macros_parameters_are_compared_as_they_are() {
            let macro_node = |params: Value| {
                json!({"type": "extension", "attrs": {
                    "extensionKey": "code",
                    "parameters": {"macroParams": params, "marks": ["a", "b"]}
                }})
            };
            let stored = doc(json!([macro_node(json!({
                "__bodyContent": {"value": "old"}, "language": null
            }))]));
            // JFM carries parameters word for word, so each of these is an edit.
            for params in [
                json!({"__bodyContent": {"value": "new"}, "language": null}),
                json!({"__bodyContent": {"value": "old"}}),
            ] {
                assert!(!same_body(&adf(&doc(json!([macro_node(params)]))), &stored));
            }
            let mut reordered =
                macro_node(json!({"__bodyContent": {"value": "old"}, "language": null}));
            reordered["attrs"]["parameters"]["marks"] = json!(["b", "a"]);
            assert!(!same_body(&adf(&doc(json!([reordered]))), &stored));
        }

        #[test]
        fn a_node_level_macros_parent_id_is_set_aside() {
            let expand = |parent: &str| {
                json!({"type": "expand", "attrs": {"title": "More"},
                       "parameters": {"macroParams": {"_parentId": {"value": parent}}},
                       "content": [paragraph("x")]})
            };
            let stored = doc(json!([expand("1")]));
            assert!(same_body(&adf(&doc(json!([expand("2")]))), &stored));
        }

        #[test]
        fn the_placeholder_local_id_is_set_aside() {
            let list = |attrs: Value| {
                json!({"type": "taskList", "attrs": attrs, "content": [
                    {"type": "taskItem", "attrs": {"localId": "abc", "state": "TODO"}}
                ]})
            };
            let stored = doc(json!([list(json!({"localId": NIL_LOCAL_ID}))]));
            assert!(same_body(&adf(&doc(json!([list(json!({}))]))), &stored));

            let mut top_level = paragraph("x");
            top_level["localId"] = json!(NIL_LOCAL_ID);
            assert!(same_body(
                &adf(&doc(json!([paragraph("x")]))),
                &doc(json!([top_level]))
            ));
        }

        #[test]
        fn a_stored_body_of_another_shape_is_a_change() {
            let written = adf(&doc(json!([paragraph("x")])));
            let mut numbered = paragraph("x");
            numbered["attrs"] = json!({"localId": 5});
            for stored in [
                doc(json!(["x"])),
                doc(json!([numbered])),
                doc(json!({"type": "paragraph"})),
            ] {
                assert!(!same_body(&written, &stored), "{stored}");
            }
        }

        #[test]
        fn a_null_node_local_id_is_set_aside() {
            let mut stored = paragraph("x");
            stored["localId"] = Value::Null;
            assert!(same_body(
                &adf(&doc(json!([paragraph("x")]))),
                &doc(json!([stored]))
            ));
        }

        #[test]
        fn parameters_without_macro_params_are_compared_as_they_are() {
            let node = |layout: &str| {
                json!({"type": "extension", "attrs": {
                    "extensionKey": "chart", "parameters": {"layout": layout}
                }})
            };
            let stored = doc(json!([node("wide")]));
            assert!(same_body(&adf(&doc(json!([node("wide")]))), &stored));
            assert!(!same_body(&adf(&doc(json!([node("full")]))), &stored));
        }

        #[test]
        fn a_parent_id_outside_macro_params_counts() {
            let node = |id: &str| json!({"type": "extension", "attrs": {"_parentId": id}});
            let stored = doc(json!([node("1")]));
            let written = doc(json!([node("2")]));
            assert!(!same_body(&adf(&written), &stored));
        }

        #[test]
        fn mark_order_and_empty_attrs_and_marks_are_set_aside() {
            let text = |marks: Value| {
                json!({"type": "paragraph", "attrs": {}, "content": [
                    {"type": "text", "text": "x", "marks": marks}
                ]})
            };
            let annotation = json!({"type": "annotation",
                                    "attrs": {"id": "c1", "annotationType": "inlineComment"}});
            let stored = doc(json!([text(json!([{"type": "code"}, annotation]))]));
            let written = doc(json!([text(json!([annotation, {"type": "code"}]))]));
            assert!(same_body(&adf(&written), &stored));

            let plain = doc(json!([{"type": "paragraph", "content": [
                {"type": "text", "text": "x", "marks": []}
            ]}]));
            assert!(same_body(&adf(&doc(json!([paragraph("x")]))), &plain));
        }
    }
}
