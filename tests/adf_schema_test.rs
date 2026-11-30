//! Integration tests for the ADF schema validator.
//!
//! Library smoke test exercising the public API from outside the crate, using
//! ADF JSON deserialised through the public `AdfDocument::from_json_str`
//! entry point — the same path real callers (Confluence/Jira API responses)
//! take.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::needless_collect)]

use jiraiya::atlassian::adf::AdfDocument;
use jiraiya::atlassian::adf_hints::hint_for;
use jiraiya::atlassian::adf_schema::{
    permits_child, validate_document, AdfSchemaViolation, Quantifier, SCHEMA_VERSION,
};

#[test]
fn schema_version_constant_is_populated() {
    assert!(!SCHEMA_VERSION.is_empty());
}

#[test]
fn well_formed_document_has_no_violations() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "hello"}]},
            {"type": "heading", "attrs": {"level": 1}, "content": [{"type": "text", "text": "world"}]}
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    assert_eq!(validate_document(&doc), vec![]);
}

#[test]
fn expand_inside_panel_is_flagged_via_public_api() {
    // A panel containing an expand — the canonical example from the issue.
    // Emits both DisallowedChild (for the expand) and Arity (panel needs 1+
    // valid children — disallowed children do not count).
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "panel",
                "attrs": {"panelType": "info"},
                "content": [
                    {
                        "type": "expand",
                        "attrs": {"title": "details"},
                        "content": [
                            {"type": "paragraph", "content": [{"type": "text", "text": "x"}]}
                        ]
                    }
                ]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);

    let disallowed: Vec<&AdfSchemaViolation> = violations
        .iter()
        .filter(|v| matches!(v, AdfSchemaViolation::DisallowedChild { .. }))
        .collect();
    assert_eq!(disallowed.len(), 1);
    match disallowed[0] {
        AdfSchemaViolation::DisallowedChild {
            child_type,
            parent_type,
            path,
        } => {
            assert_eq!(child_type, "expand");
            assert_eq!(parent_type, "panel");
            assert_eq!(path, &vec![0_usize, 0]);
        }
        other => unreachable!("filtered to DisallowedChild, got {other:?}"),
    }
}

#[test]
fn empty_bullet_list_flagged_arity_via_public_api() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {"type": "bulletList", "content": []}
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);
    assert_eq!(violations.len(), 1);
    match &violations[0] {
        AdfSchemaViolation::Arity {
            parent_type,
            atoms,
            expected,
            actual,
            path,
        } => {
            assert_eq!(parent_type, "bulletList");
            assert_eq!(atoms, &vec!["listItem"]);
            assert_eq!(expected, &Quantifier::OneOrMore);
            assert_eq!(*actual, 0);
            assert_eq!(path, &vec![0_usize]);
        }
        other => panic!("expected Arity, got {other:?}"),
    }
}

#[test]
fn media_single_with_two_media_flagged_via_public_api() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "mediaSingle",
                "content": [
                    {"type": "media", "attrs": {"id": "a", "type": "file", "collection": "x"}},
                    {"type": "media", "attrs": {"id": "b", "type": "file", "collection": "x"}}
                ]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);
    let arity: Vec<&AdfSchemaViolation> = violations
        .iter()
        .filter(|v| matches!(v, AdfSchemaViolation::Arity { .. }))
        .collect();
    assert_eq!(arity.len(), 1, "got: {violations:?}");
    match arity[0] {
        AdfSchemaViolation::Arity {
            parent_type,
            expected,
            actual,
            ..
        } => {
            assert_eq!(parent_type, "mediaSingle");
            assert_eq!(expected, &Quantifier::Exactly(1));
            assert_eq!(*actual, 2);
        }
        other => unreachable!("filtered to Arity, got {other:?}"),
    }
}

#[test]
fn permits_child_is_callable_externally() {
    // Round-trips through the public re-export.
    assert!(permits_child("tableCell", "nestedExpand"));
    assert!(!permits_child("tableCell", "expand"));
}

#[test]
fn invalid_panel_type_flagged_via_public_api() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "panel",
                "attrs": {"panelType": "purple"},
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);
    let invalid = violations
        .iter()
        .filter(|v| matches!(v, AdfSchemaViolation::InvalidAttr { .. }))
        .collect::<Vec<_>>();
    assert_eq!(invalid.len(), 1, "got: {violations:?}");
    let _ = &invalid;
    match invalid[0] {
        AdfSchemaViolation::InvalidAttr {
            node_type,
            attr_name,
            ..
        } => {
            assert_eq!(node_type, "panel");
            assert_eq!(attr_name, "panelType");
        }
        other => unreachable!("filtered to InvalidAttr, got {other:?}"),
    }
}

#[test]
fn missing_panel_type_flagged_via_public_api() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "panel",
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);
    let missing: Vec<&AdfSchemaViolation> = violations
        .iter()
        .filter(|v| matches!(v, AdfSchemaViolation::MissingAttr { .. }))
        .collect();
    assert_eq!(missing.len(), 1, "got: {violations:?}");
    match missing[0] {
        AdfSchemaViolation::MissingAttr {
            node_type,
            attr_name,
            ..
        } => {
            assert_eq!(node_type, "panel");
            assert_eq!(attr_name, "panelType");
        }
        other => unreachable!("filtered to MissingAttr, got {other:?}"),
    }
}

#[test]
fn code_mark_on_heading_text_validates_via_public_api() {
    // Heading text takes `code`, alone or with `link`, as the schema says
    // and Confluence and Jira store it (issue rust-works/jiraiya#119).
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "heading",
                "attrs": {"level": 2},
                "content": [
                    {"type": "text", "text": "Run "},
                    {"type": "text", "text": "cargo build", "marks": [{"type": "code"}]},
                    {"type": "text", "text": " docs", "marks": [
                        {"type": "code"},
                        {"type": "link", "attrs": {"href": "https://example.com"}}
                    ]}
                ]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    assert_eq!(validate_document(&doc), vec![]);
}

#[test]
fn inline_macro_marks_validate_via_public_api() {
    // Issue rust-works/jiraiya#141: an inline macro's own `fragment` and `dataConsumer` marks.
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "paragraph",
                "content": [
                    {"type": "inlineExtension",
                     "attrs": {"extensionKey": "anchor", "extensionType": "com.atlassian.confluence.macro.core"},
                     "marks": [
                        {"type": "fragment", "attrs": {"localId": "f1", "name": "frag"}},
                        {"type": "dataConsumer", "attrs": {"sources": ["x"]}}
                     ]}
                ]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    assert_eq!(validate_document(&doc), vec![]);
}

#[test]
fn text_mark_on_mention_flagged_naming_the_mention_via_public_api() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "hi "},
                    {"type": "mention", "attrs": {"id": "abc"},
                     "marks": [{"type": "strong"}]}
                ]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);
    assert_eq!(violations.len(), 1, "got: {violations:?}");
    assert_eq!(
        violations[0].to_string(),
        "ADF schema violation at /0/1: 'strong' mark is not permitted on 'mention'"
    );
}

#[test]
fn link_mark_with_relative_and_fragment_hrefs_validates_via_public_api() {
    // `link.href` is a plain string in the ADF schema; Confluence stores
    // fragments and relative references as written (issue #118).
    let json = r##"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "top",
                     "marks": [{"type": "link", "attrs": {"href": "#Top-heading"}}]},
                    {"type": "text", "text": "page",
                     "marks": [{"type": "link", "attrs": {"href": "/wiki/spaces/ENG/overview"}}]}
                ]
            }
        ]
    }"##;
    let doc = AdfDocument::from_json_str(json).unwrap();
    assert_eq!(validate_document(&doc), vec![]);
}

#[test]
fn link_mark_with_non_string_href_flagged_via_public_api() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "click",
                     "marks": [{"type": "link", "attrs": {"href": 42}}]}
                ]
            }
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);
    let invalid_marks: Vec<&AdfSchemaViolation> = violations
        .iter()
        .filter(|v| matches!(v, AdfSchemaViolation::InvalidMarkAttr { .. }))
        .collect();
    assert_eq!(invalid_marks.len(), 1, "got: {violations:?}");
}

#[test]
fn heading_level_out_of_range_flagged_via_public_api() {
    let json = r#"{
        "version": 1,
        "type": "doc",
        "content": [
            {"type": "heading", "attrs": {"level": 7}, "content": [{"type": "text", "text": "x"}]}
        ]
    }"#;
    let doc = AdfDocument::from_json_str(json).unwrap();
    let violations = validate_document(&doc);
    let invalid: Vec<&AdfSchemaViolation> = violations
        .iter()
        .filter(|v| matches!(v, AdfSchemaViolation::InvalidAttr { .. }))
        .collect();
    assert_eq!(invalid.len(), 1, "got: {violations:?}");
}

#[test]
fn status_hex_color_validates_and_round_trips_via_public_api() {
    let value = serde_json::json!({
        "version": 1,
        "type": "doc",
        "content": [{"type": "paragraph", "content": [{
            "type": "status",
            "attrs": {"text": "Ready", "color": "#aB12Cd", "localId": "status-1"}
        }]}]
    });
    let doc = AdfDocument::from_json_str(&value.to_string()).unwrap();
    assert_eq!(validate_document(&doc), vec![]);
    assert_eq!(serde_json::to_value(&doc).unwrap(), value);
}

#[test]
fn status_hex_color_survives_jfm_round_trip() {
    use jiraiya::atlassian::convert::{adf_to_markdown, markdown_to_adf};

    let input = ":status[Ready]{color=#aB12Cd}\n";
    let doc = markdown_to_adf(input).unwrap();
    assert_eq!(validate_document(&doc), vec![]);
    let rendered = adf_to_markdown(&doc).unwrap();
    assert_eq!(rendered, input);
    assert_eq!(markdown_to_adf(&rendered).unwrap(), doc);
}

/// Every panel type the pinned upstream schema lists can be written
/// (issue #74).
#[test]
fn every_upstream_panel_type_validates() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../assets/adf-schema/full.json")).unwrap();
    let types = schema
        .pointer("/definitions/panel_node/properties/attrs/properties/panelType/enum")
        .and_then(serde_json::Value::as_array)
        .unwrap();
    assert!(types.iter().any(|t| t == "tip"), "{types:?}");
    for panel_type in types {
        let doc: AdfDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "panel", "attrs": {"panelType": panel_type},
                "content": [{"type": "paragraph"}]}]
        }))
        .unwrap();
        assert_eq!(validate_document(&doc), vec![], "{panel_type}");
    }
}

/// Confluence and JIRA refuse a document with `parameters` beside an expand's
/// attributes, so it is refused here (issue #74).
#[test]
fn expand_parameters_are_flagged_via_public_api() {
    let expand = |node_type: &str, extra: serde_json::Value| {
        let mut node = serde_json::json!({"type": node_type, "attrs": {"title": "t"},
            "content": [{"type": "paragraph"}]});
        node.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        node
    };
    for (node_type, content) in [
        (
            "expand",
            serde_json::json!([expand(
                "expand",
                serde_json::json!({"parameters": {"macroMetadata": {}}})
            )]),
        ),
        (
            "nestedExpand",
            serde_json::json!([{"type": "table", "content": [{"type": "tableRow", "content": [
                {"type": "tableCell", "content": [
                    expand("nestedExpand", serde_json::json!({"parameters": {}}))
                ]}
            ]}]}]),
        ),
    ] {
        let doc: AdfDocument = serde_json::from_value(
            serde_json::json!({"version": 1, "type": "doc", "content": content}),
        )
        .unwrap();
        let violations = validate_document(&doc);
        assert_eq!(violations.len(), 1, "{violations:?}");
        match &violations[0] {
            AdfSchemaViolation::InvalidAttr {
                node_type: flagged,
                attr_name,
                ..
            } => {
                assert_eq!(flagged, node_type);
                assert_eq!(attr_name, "parameters");
            }
            other => panic!("expected InvalidAttr, got {other:?}"),
        }
        assert!(hint_for(&violations[0]).unwrap().contains("params"));
    }
    let doc: AdfDocument = serde_json::from_value(serde_json::json!({"version": 1, "type": "doc",
        "content": [expand("expand", serde_json::json!({}))]}))
    .unwrap();
    assert_eq!(validate_document(&doc), vec![]);
}
