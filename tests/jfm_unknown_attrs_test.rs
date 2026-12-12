//! What JFM cannot write of a node is kept, and what it can is not made worse.
//!
//! `convert from-adf` writes an attribute or field it does not model, on a node
//! it otherwise handles, as `adf-unsupported` JSON, where it used to drop it
//! (rust-works/jiraiya#871). The schema-driven check of every node and mark
//! type is in `jfm_schema_round_trip_test.rs`. This file holds the cases of
//! the issue, and the other half: a node that holds only what JFM writes is
//! still written as JFM, so that ordinary content reads as it did.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiraiya::atlassian::adf::AdfDocument;
use jiraiya::atlassian::adf_compare::same_document;
use jiraiya::atlassian::convert::{adf_to_markdown, markdown_to_adf};
use jiraiya::atlassian::warnings;
use serde_json::{json, Map, Value};

fn doc(content: Value) -> Value {
    json!({"version": 1, "type": "doc", "content": [content]})
}

/// `value` written as JFM and read back, with the JFM.
fn round_trip(value: &Value) -> (String, Value) {
    let parsed: AdfDocument = serde_json::from_value(value.clone()).unwrap();
    let (jfm, warned) = warnings::collect_sync(|| adf_to_markdown(&parsed).unwrap());
    assert!(warned.is_empty(), "{warned:?}");
    let back = markdown_to_adf(&jfm).unwrap();
    (jfm, serde_json::to_value(back).unwrap())
}

fn text(s: &str) -> Value {
    json!({"type": "text", "text": s})
}

/// The cases of the issue, and what was lost by a node with a field, or an
/// attribute, that the crate does not model.
#[test]
fn what_the_crate_does_not_model_is_kept() {
    let cases = [
        // The attributes of a paragraph.
        json!({"type": "paragraph", "attrs": {"futureAttr": "keep"}, "content": [text("a")]}),
        // A field beside them.
        json!({"type": "paragraph", "futureKey": "keep", "content": [text("a")]}),
        // A status.
        json!({"type": "paragraph", "content": [
            {"type": "status", "attrs": {"text": "X", "color": "red", "futureAttr": "keep"}}
        ]}),
        // An attribute on the text, on a mark of it, and a field of a mark.
        json!({"type": "paragraph", "content": [
            {"type": "text", "text": "a", "attrs": {"futureAttr": "keep"}}
        ]}),
        json!({"type": "paragraph", "content": [
            {"type": "text", "text": "a", "marks": [
                {"type": "strong", "attrs": {"futureAttr": "keep"}}
            ]}
        ]}),
        json!({"type": "paragraph", "content": [
            {"type": "text", "text": "a", "marks": [
                {"type": "textColor", "attrs": {"color": "#ff0000"}, "futureKey": "keep"}
            ]}
        ]}),
        // In a list item, which is written as part of its list.
        json!({"type": "bulletList", "content": [
            {"type": "listItem", "attrs": {"futureAttr": "keep"},
             "content": [{"type": "paragraph", "content": [text("a")]}]}
        ]}),
        // A paragraph that is the first of a list item is written unwrapped.
        json!({"type": "bulletList", "content": [
            {"type": "listItem", "content": [
                {"type": "paragraph", "attrs": {"futureAttr": "keep"}, "content": [text("a")]}
            ]}
        ]}),
        // A paragraph that is a table cell in a pipe table is written unwrapped.
        json!({"type": "table", "content": [
            {"type": "tableRow", "content": [
                {"type": "tableHeader", "content": [
                    {"type": "paragraph", "futureKey": "keep", "content": [text("a")]}
                ]}
            ]},
            {"type": "tableRow", "content": [
                {"type": "tableCell", "content": [
                    {"type": "paragraph", "content": [text("b")]}
                ]}
            ]}
        ]}),
        // The code of a code block.
        json!({"type": "codeBlock", "content": [
            {"type": "text", "text": "x", "attrs": {"futureAttr": "keep"}}
        ]}),
        // Cases that were kept before, in the same way.
        json!({"type": "panel", "attrs": {"panelType": "info", "futureAttr": "keep"},
               "content": [{"type": "paragraph", "content": [text("a")]}]}),
        json!({"type": "paragraph", "content": [
            {"type": "text", "text": "a", "marks": [
                {"type": "link", "attrs": {"href": "https://example.com/", "futureAttr": "keep"}}
            ]}
        ]}),
    ];
    for case in cases {
        let original = doc(case);
        let (jfm, back) = round_trip(&original);
        assert!(
            jfm.contains("adf-unsupported"),
            "not written as JSON:\n{jfm}"
        );
        assert_eq!(back, original, "{jfm}");
    }
}

/// A task list that JFM cannot spell at all (one with a `blockTaskItem`, or one
/// that starts with a nested list) is JSON already, and an unknown attribute on
/// it, or on an item or the nested list, comes back with it.
#[test]
fn unknown_attributes_in_task_lists_that_have_no_spelling_are_kept() {
    let item = |state: &str, id: &str| {
        json!({"type": "taskItem", "attrs": {"localId": id, "state": state},
               "content": [text("a")]})
    };
    let block_item = json!({"type": "blockTaskItem",
        "attrs": {"localId": "b", "state": "TODO"},
        "content": [{"type": "paragraph", "content": [text("b")]}]});
    let cases = [
        // A blockTaskItem list that also has an unknown attribute.
        json!({"type": "taskList", "attrs": {"localId": "l", "futureAttr": "keep"},
               "content": [item("TODO", "i"), block_item]}),
        // The same, with the unknown attribute on an item beside it.
        json!({"type": "taskList", "attrs": {"localId": "l"},
               "content": [
                   {"type": "taskItem", "futureKey": "keep",
                    "attrs": {"localId": "i", "state": "TODO"}, "content": [text("a")]},
                   block_item]}),
        // A list that starts with a nested one, with a field on the nested one.
        json!({"type": "taskList", "attrs": {"localId": "l"},
               "content": [
                   {"type": "taskList", "futureKey": "keep", "attrs": {"localId": "n"},
                    "content": [item("TODO", "i")]},
                   item("DONE", "j")]}),
    ];
    for case in cases {
        let original = doc(case);
        let (jfm, back) = round_trip(&original);
        assert!(jfm.contains("adf-unsupported"), "{jfm}");
        assert_eq!(back, original, "{jfm}");
    }
}

/// A nested list that follows an empty task item is written under it, so it
/// reads back as the item's sibling; one with an unknown attribute, or an empty
/// item that has one, is kept as JSON where it stands.
#[test]
fn unknown_attributes_in_a_list_after_an_empty_task_item_are_kept() {
    let empty = |extra: Value| {
        let mut item = json!({"type": "taskItem",
            "attrs": {"localId": "e", "state": "TODO"}});
        for (key, value) in extra.as_object().unwrap() {
            item["attrs"][key] = value.clone();
        }
        item
    };
    let nested = |attrs: Value| {
        json!({"type": "taskList", "attrs": attrs,
               "content": [{"type": "taskItem",
                            "attrs": {"localId": "i", "state": "TODO"},
                            "content": [text("a")]}]})
    };
    let cases = [
        // The nested list has one.
        (
            empty(json!({})),
            nested(json!({"localId": "n", "futureAttr": "keep"})),
        ),
        // The empty item has one.
        (
            empty(json!({"futureAttr": "keep"})),
            nested(json!({"localId": "n"})),
        ),
        // Neither does, as a control: it is still JFM.
        (empty(json!({})), nested(json!({"localId": "n"}))),
    ];
    for (i, (first, second)) in cases.into_iter().enumerate() {
        let original = doc(json!({"type": "taskList", "attrs": {"localId": "l"},
                                  "content": [first, second]}));
        let (jfm, back) = round_trip(&original);
        assert_eq!(back, original, "{jfm}");
        assert_eq!(jfm.contains("adf-unsupported"), i < 2, "{i}: {jfm}");
    }
}

fn task_item(id: &str, words: Option<&str>) -> Value {
    let mut item = json!({"type": "taskItem", "attrs": {"localId": id, "state": "TODO"}});
    if let Some(words) = words {
        item["content"] = json!([text(words)]);
    }
    item
}

fn task_list(id: &str, items: Value) -> Value {
    json!({"type": "taskList", "attrs": {"localId": id}, "content": items})
}

/// A nested list that has no spelling is a block of JSON where it stands, and
/// the items around it stay JFM: it reads back as the list it was.
#[test]
fn an_unwritable_nested_list_leaves_the_items_around_it_as_jfm() {
    let block_list = task_list(
        "n",
        json!([{"type": "blockTaskItem", "attrs": {"localId": "b", "state": "TODO"},
                "content": [{"type": "paragraph", "content": [text("b")]}]}]),
    );
    let mut with_attr = task_list("n", json!([task_item("i", Some("c"))]));
    with_attr["attrs"]["futureAttr"] = json!("keep");
    for (before, nested, marker) in [
        (Some("a"), block_list.clone(), "- [ ] a {localId=e}\n"),
        (Some("a"), with_attr.clone(), "- [ ] a {localId=e}\n"),
        // Under an empty item too, whatever the nested list holds
        // (rust-works/jiraiya#882).
        (None, block_list, "- [ ]  {localId=e}\n"),
        (None, with_attr, "- [ ]  {localId=e}\n"),
    ] {
        let original = doc(task_list("l", json!([task_item("e", before), nested])));
        let (jfm, back) = round_trip(&original);
        assert!(
            jfm.starts_with(&format!("{marker}  ```adf-unsupported\n")),
            "{jfm}"
        );
        assert_eq!(back, original, "{jfm}");
    }
}

/// What an ordinary task list, or one of its items, has that JFM does not
/// write makes the list JSON, as do marks on an item.
#[test]
fn unknown_attributes_and_marks_on_a_list_or_item_are_kept() {
    let list = || task_list("l", json!([task_item("i", Some("a"))]));
    let mut on_list = list();
    on_list["attrs"]["futureAttr"] = json!("keep");
    let mut on_item = list();
    on_item["content"][0]["attrs"]["futureAttr"] = json!("keep");
    let mut mark_on_task = list();
    mark_on_task["content"][0]["marks"] = json!([{"type": "futureMark"}]);
    let mark_on_item = json!({"type": "bulletList", "content": [
        {"type": "listItem", "marks": [{"type": "futureMark"}],
         "content": [{"type": "paragraph", "content": [text("a")]}]}
    ]});
    for case in [on_list, on_item, mark_on_task, mark_on_item] {
        let original = doc(case);
        let (jfm, back) = round_trip(&original);
        assert!(jfm.starts_with("```adf-unsupported\n"), "{jfm}");
        assert_eq!(back, original, "{jfm}");
    }
}

/// A task or decision item holds a line of text. ADF does not allow a block
/// there, but one that is read with a field JFM does not write still comes
/// back: its list is JSON, as a block of JSON after the item's marker would be
/// read as text.
#[test]
fn an_unwritable_block_inside_a_task_or_decision_item_makes_its_list_json() {
    let paragraph = |key: &str| {
        let mut node = json!({"type": "paragraph", "content": [text("a")]});
        match key {
            "attr" => node["attrs"] = json!({"futureAttr": "keep"}),
            "field" => node["futureKey"] = json!("keep"),
            _ => node["localId"] = json!("top"),
        }
        node
    };
    let task = |content: Value| {
        task_list(
            "l",
            json!([{"type": "taskItem", "attrs": {"localId": "i", "state": "TODO"},
                    "content": content}]),
        )
    };
    let mut inner = task_item("j", Some("b"));
    inner["attrs"]["futureAttr"] = json!("keep");
    let cases = [
        task(json!([paragraph("attr")])),
        task(json!([paragraph("field")])),
        task(json!([paragraph("localId")])),
        // After the first paragraph, and after text.
        task(json!([{"type": "paragraph", "content": [text("z")]}, paragraph("attr")])),
        task(json!([text("z"), paragraph("field")])),
        // A task item inside a task item, as some Confluence pages have.
        task(json!([inner])),
        json!({"type": "decisionList", "attrs": {"localId": "l"}, "content": [
            {"type": "decisionItem", "attrs": {"localId": "i", "state": "DECIDED"},
             "content": [paragraph("attr")]}
        ]}),
    ];
    for case in cases {
        let original = doc(case);
        let (jfm, back) = round_trip(&original);
        assert!(jfm.starts_with("```adf-unsupported\n"), "{jfm}");
        assert_eq!(back, original, "{jfm}");
    }
}

/// The JSON a node is kept as is that of the node alone, so that what is
/// written around it is still JFM.
#[test]
fn only_the_node_that_holds_it_is_preserved() {
    let original = json!({"version": 1, "type": "doc", "content": [
        {"type": "paragraph", "content": [text("plain")]},
        {"type": "paragraph", "futureKey": "keep", "content": [text("kept")]},
        {"type": "heading", "attrs": {"level": 2}, "content": [text("head")]}
    ]});
    let (jfm, back) = round_trip(&original);
    assert_eq!(back, original, "{jfm}");
    assert!(jfm.starts_with("plain\n\n```adf-unsupported\n"), "{jfm}");
    assert!(jfm.ends_with("```\n\n## head\n"), "{jfm}");
    assert_eq!(jfm.matches("adf-unsupported").count(), 1, "{jfm}");
}

/// Attributes that start `__` are the editors' own, and are not carried; nor is
/// an id that says nothing. Neither makes a node unwritable.
#[test]
fn editor_attributes_and_empty_ids_are_still_set_aside() {
    let original = doc(json!({
        "type": "paragraph",
        "attrs": {"__editorOnly": "x", "localId": ""},
        "content": [
            {"type": "text", "text": "a", "marks": [
                {"type": "strong", "attrs": {"__editorOnly": "x"}}
            ]},
            {"type": "status", "attrs": {
                "text": "X", "color": "red", "localId": null, "__editorOnly": "x"
            }}
        ]
    }));
    let (jfm, back) = round_trip(&original);
    assert_eq!(jfm, "**a**:status[X]{color=red}\n");
    let expected = doc(json!({
        "type": "paragraph",
        "content": [
            {"type": "text", "text": "a", "marks": [{"type": "strong"}]},
            {"type": "status", "attrs": {"text": "X", "color": "red"}}
        ]
    }));
    assert!(same_document(Some(&back), Some(&expected)), "{back}");
}

/// Ordinary content has no extra syntax: a plain paragraph is a line of text.
#[test]
fn ordinary_content_is_plain_text() {
    let (jfm, _) = round_trip(&doc(
        json!({"type": "paragraph", "content": [text("just text")]}),
    ));
    assert_eq!(jfm, "just text\n");
    let (jfm, _) = round_trip(&doc(
        json!({"type": "paragraph", "attrs": {"localId": "abc"}, "content": [text("a")]}),
    ));
    assert!(!jfm.contains("adf-unsupported"), "{jfm}");
}

// ── The attributes of the published schema ──────────────────────────

const SCHEMA: &str = include_str!("../assets/adf-schema/full.json");

/// The attributes Atlassian's schema lists for a node type.
fn published_attrs(node_type: &str) -> Vec<String> {
    let schema: Value = serde_json::from_str(SCHEMA).unwrap();
    let name = format!("{node_type}_node");
    let props = &schema["definitions"][&name]["properties"]["attrs"]["properties"];
    props
        .as_object()
        .unwrap_or_else(|| panic!("no attributes listed for {name}"))
        .keys()
        .cloned()
        .collect()
}

/// A value of the kind the schema gives an attribute.
fn value_of(node_type: &str, attr: &str) -> Value {
    match (node_type, attr) {
        ("heading", "level") => json!(2),
        ("orderedList", "order") => json!(3),
        ("taskItem", "state") => json!("TODO"),
        ("decisionItem", "state") => json!("DECIDED"),
        (_, "parameters") => json!({"macroParams": {}}),
        (_, "localId") => json!("an-id"),
        (_, "layout") => json!("default"),
        ("status", "color") => json!("red"),
        ("date", "timestamp") => json!("1700000000000"),
        ("mention", "userType") => json!("DEFAULT"),
        ("mention", "accessLevel") => json!("CONTAINER"),
        (_, "extensionType") => json!("com.example.macro"),
        (_, "extensionKey") => json!("example"),
        _ => json!("x"),
    }
}

/// `node_type` with every attribute the schema lists for it.
fn with_all_attrs(node_type: &str, content: Option<Value>) -> Value {
    let attrs: Map<String, Value> = published_attrs(node_type)
        .into_iter()
        .map(|attr| {
            let value = value_of(node_type, &attr);
            (attr, value)
        })
        .collect();
    let mut node = json!({"type": node_type, "attrs": attrs});
    if let Some(content) = content {
        node["content"] = content;
    }
    node
}

fn paragraph() -> Value {
    json!({"type": "paragraph", "content": [text("a")]})
}

/// A node with every attribute that Atlassian's schema lists is JFM, not JSON:
/// the attributes that JFM is said to read are all it reads, and those are the
/// ones the schema has. A node type's attribute missing from the list in
/// `plain_attrs` would send ordinary content from Atlassian to JSON.
#[test]
fn published_attributes_do_not_make_a_node_unwritable() {
    let inline = |node: Value| json!({"type": "paragraph", "content": [text("a"), node]});
    let cases: Vec<(&str, Value)> = vec![
        (
            "paragraph",
            with_all_attrs("paragraph", Some(json!([text("a")]))),
        ),
        (
            "heading",
            with_all_attrs("heading", Some(json!([text("a")]))),
        ),
        (
            "blockquote",
            with_all_attrs("blockquote", Some(json!([paragraph()]))),
        ),
        ("rule", with_all_attrs("rule", None)),
        (
            "bulletList",
            with_all_attrs(
                "bulletList",
                Some(json!([with_all_attrs(
                    "listItem",
                    Some(json!([paragraph()]))
                )])),
            ),
        ),
        (
            "orderedList",
            with_all_attrs(
                "orderedList",
                Some(json!([with_all_attrs(
                    "listItem",
                    Some(json!([paragraph()]))
                )])),
            ),
        ),
        (
            "taskList",
            with_all_attrs(
                "taskList",
                Some(json!([with_all_attrs(
                    "taskItem",
                    Some(json!([text("a")]))
                )])),
            ),
        ),
        (
            "decisionList",
            with_all_attrs(
                "decisionList",
                Some(json!([with_all_attrs(
                    "decisionItem",
                    Some(json!([text("a")]))
                )])),
            ),
        ),
        (
            "expand",
            with_all_attrs("expand", Some(json!([paragraph()]))),
        ),
        (
            "nestedExpand",
            json!({"type": "table", "content": [{"type": "tableRow", "content": [
                {"type": "tableCell", "content": [
                    with_all_attrs("nestedExpand", Some(json!([paragraph()])))
                ]}
            ]}]}),
        ),
        ("layoutSection", {
            let mut section = with_all_attrs(
                "layoutSection",
                Some(json!([with_all_attrs(
                    "layoutColumn",
                    Some(json!([paragraph()]))
                )])),
            );
            section["content"][0]["attrs"]["width"] = json!(100);
            section["content"][0]["attrs"]["valign"] = json!("top");
            section
        }),
        ("extension", with_all_attrs("extension", None)),
        (
            "bodiedExtension",
            with_all_attrs("bodiedExtension", Some(json!([paragraph()]))),
        ),
        ("emoji", inline(with_all_attrs("emoji", None))),
        ("status", inline(with_all_attrs("status", None))),
        ("date", inline(with_all_attrs("date", None))),
        ("mention", inline(with_all_attrs("mention", None))),
        ("placeholder", inline(with_all_attrs("placeholder", None))),
    ];
    for (name, node) in cases {
        let original = doc(node);
        let (jfm, back) = round_trip(&original);
        assert!(
            !jfm.contains("adf-unsupported"),
            "{name} with every attribute the schema lists is kept as JSON:\n{jfm}"
        );
        assert!(
            same_document(Some(&back), Some(&original)),
            "{name}:\n{jfm}\n{original}\n{back}"
        );
    }
}

/// Text with something JFM does not write stays apart from the text beside
/// it, which would otherwise take it over, or take its place.
#[test]
fn unknown_data_on_text_beside_other_text_is_kept_on_that_text() {
    let extras = [
        ("futureKey", json!("keep")),
        ("localId", json!("t")),
        ("parameters", json!({"a": 1})),
        ("attrs", json!({"futureAttr": "keep"})),
    ];
    let marks = [
        None,
        Some(json!([{"type": "code"}])),
        Some(json!([{"type": "strong"}])),
    ];
    for marks in &marks {
        for (key, value) in &extras {
            for odd in 0..3 {
                let mut texts = vec![text("a "), text("b"), text(" c")];
                if let Some(marks) = marks {
                    for node in &mut texts {
                        node["marks"] = marks.clone();
                    }
                }
                texts[odd][*key] = value.clone();
                let original = doc(json!({"type": "paragraph", "content": texts}));
                let (jfm, back) = round_trip(&original);
                // Plain text on the same side of the odd one is one node as
                // read, as it is for any text.
                let mut expected = original;
                let content = expected["content"][0]["content"].as_array_mut().unwrap();
                if marks.as_ref().is_none_or(|m| m[0]["type"] == "code") && odd != 1 {
                    let first = usize::from(odd == 0);
                    let second = content.remove(first + 1);
                    let joined = format!(
                        "{}{}",
                        content[first]["text"].as_str().unwrap(),
                        second["text"].as_str().unwrap()
                    );
                    content[first]["text"] = json!(joined);
                }
                assert_eq!(back, expected, "{jfm}");
            }
        }
    }
}

/// An attribute the editors add for themselves does not make text JSON.
#[test]
fn text_with_only_an_editor_attribute_is_written_as_text() {
    let original = doc(json!({"type": "paragraph", "content": [
        {"type": "text", "text": "hello", "attrs": {"__x": 1}}
    ]}));
    let (jfm, _) = round_trip(&original);
    assert_eq!(jfm.trim_end(), "hello");
}
