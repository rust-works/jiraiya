//! Whether a write would leave a stored ADF body as it is.
//!
//! A document read from Jira or Confluence and written back unchanged converts
//! to the ADF the server already holds, apart from what the server keeps for
//! itself and JFM does not carry. [`same_body`] compares the two with those
//! differences set aside, so a write can skip an update that would change
//! nothing but the version number.
//!
//! It errs towards "changed": only the members of a node and of its `attrs`
//! listed at [`same_body`] are set aside, and attribute values (a macro's
//! `parameters`, a card's `data`) are compared as they are, so a real edit is
//! never mistaken for none.

use serde_json::{Map, Value};

use crate::atlassian::adf::AdfDocument;

/// The placeholder `localId` some content is stored with, which JFM does not
/// write.
const NIL_LOCAL_ID: &str = "00000000-0000-0000-0000-000000000000";

/// Whether writing `written` would store the body `stored` already holds.
///
/// Set aside on both sides, on each node and mark:
///
/// - attributes whose names start `__`, which Atlassian's editors add for
///   their own use and JFM does not carry;
/// - `_parentId` in a macro's `macroParams`, the ID of the content holding the
///   macro, which Confluence fills in;
/// - a `localId` that is empty, `null` or the all-zero placeholder, and any
///   attribute that is `null`;
/// - an empty `attrs` object or `marks` list, which say the same as none;
/// - the order of a node's marks, which are a set.
pub(crate) fn same_body(written: &AdfDocument, stored: &Value) -> bool {
    // A document that cannot be serialized is not skipped.
    serde_json::to_value(written).is_ok_and(|written| node(&written) == node(stored))
}

/// A node, mark or the document, with what [`same_body`] sets aside removed
/// and its marks in a fixed order.
fn node(value: &Value) -> Value {
    let Value::Object(members) = value else {
        return value.clone();
    };
    let mut out = Map::new();
    for (key, value) in members {
        let value = match (key.as_str(), value) {
            ("attrs", Value::Object(attrs)) => normalize_attrs(attrs),
            ("marks", Value::Array(marks)) => sorted_marks(marks),
            ("content", Value::Array(children)) => {
                Value::Array(children.iter().map(node).collect())
            }
            ("localId", id) if is_blank_local_id(id) => continue,
            ("parameters", parameters) => without_macro_parent(parameters),
            (_, value) => value.clone(),
        };
        if !value.is_null() {
            out.insert(key.clone(), value);
        }
    }
    Value::Object(out)
}

/// A node's or mark's `attrs`, without the members [`same_body`] sets aside;
/// `null` when none is left.
fn normalize_attrs(attrs: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (key, value) in attrs {
        if key.starts_with("__")
            || value.is_null()
            || (key == "localId" && is_blank_local_id(value))
        {
            continue;
        }
        let value = if key == "parameters" {
            without_macro_parent(value)
        } else {
            value.clone()
        };
        out.insert(key.clone(), value);
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

/// Whether `id` is a `localId` that identifies nothing.
fn is_blank_local_id(id: &Value) -> bool {
    match id {
        Value::Null => true,
        Value::String(id) => id.is_empty() || id == NIL_LOCAL_ID,
        _ => false,
    }
}

/// A macro's `parameters` without the `_parentId` of its `macroParams`, and
/// otherwise as they are.
fn without_macro_parent(parameters: &Value) -> Value {
    let mut parameters = parameters.clone();
    if let Some(params) = parameters
        .get_mut("macroParams")
        .and_then(Value::as_object_mut)
    {
        params.remove("_parentId");
    }
    parameters
}

/// `marks`, each normalized, in the order of their JSON text; `null` when
/// there are none.
fn sorted_marks(marks: &[Value]) -> Value {
    if marks.is_empty() {
        return Value::Null;
    }
    let mut keyed: Vec<(String, Value)> = marks
        .iter()
        .map(|mark| {
            let mark = node(mark);
            (canonical(&mark), mark)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    Value::Array(keyed.into_iter().map(|(_, mark)| mark).collect())
}

/// JSON text of `value` with every object's keys in order, whatever order the
/// map keeps them in.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut members: Vec<(&String, &Value)> = map.iter().collect();
            members.sort_by(|a, b| a.0.cmp(b.0));
            let members: Vec<String> = members
                .into_iter()
                .map(|(key, value)| format!("{}:{}", Value::from(key.as_str()), canonical(value)))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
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
        let table = |id: &str| json!({"type": "table", "attrs": {"localId": id}, "content": []});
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

    #[test]
    fn canonical_text_ignores_key_order() {
        let a: Value = serde_json::from_str(r#"{"b":1,"a":[{"d":null,"c":"x"}]}"#).unwrap();
        assert_eq!(canonical(&a), r#"{"a":[{"c":"x","d":null}],"b":1}"#);
    }
}
