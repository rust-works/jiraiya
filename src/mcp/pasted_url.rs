//! Key and ID parameters that also take a URL (rust-works/jiraiya#440).
//!
//! Rather than a parser on each tool's parameter struct, they are handled
//! once, in [`JiraiyaServer`](super::server::JiraiyaServer), as `profile` and
//! `instance` are (see [`super::call_target`]):
//!
//! - [`kind_of`] names, for a tool and parameter, what the parameter holds:
//!   by the parameter's name, and for a Confluence `id` by the tool;
//! - [`describe_parameters`] says in each such parameter's description that
//!   it takes a URL, and lets an integer one (`board_id`, `sprint_id`) be a
//!   string, when the router is built;
//! - [`resolve_arguments`] replaces each URL in a call's arguments with the
//!   key or ID it names, with [`crate::atlassian::pasted_url::resolve`],
//!   before the tool's own parameters are parsed;
//! - the server runs the tool inside
//!   [`with_pasted_urls`](crate::atlassian::pasted_url::with_pasted_urls), so
//!   loading credentials refuses a URL for another site before any request.
//!
//! A new tool whose key or ID parameter uses one of the names [`kind_of`]
//! knows (`key`, `keys`, `issue_keys`, `before`, `page_id`, `space_key`, `board_id`,
//! ...) takes URLs with no change. One with another name, or a Confluence
//! `id`, is added to [`kind_of`]; a test fails until it is.

use rmcp::model::JsonObject;
use serde_json::Value;
use url::Url;

use crate::atlassian::pasted_url::{resolve, RefKind};

/// Confluence tools whose `id` is a page or a blog post (with `blog: true`).
const CONTENT_ID_TOOLS: [&str; 11] = [
    "confluence_comment_add",
    "confluence_comment_add_inline",
    "confluence_comment_audit",
    "confluence_comment_list",
    "confluence_comment_reanchor",
    "confluence_compare",
    "confluence_download",
    "confluence_history",
    "confluence_label_add",
    "confluence_label_list",
    "confluence_label_remove",
];

/// Confluence tools whose `id` names something other than a page, folder or
/// blog post.
const NOT_CONTENT_ID_TOOLS: [&str; 1] = ["confluence_template_read"];

/// What parameter `param` of `tool` holds, if it is a key or ID that may be
/// given as a URL.
#[must_use]
pub fn kind_of(tool: &str, param: &str) -> Option<RefKind> {
    if tool.starts_with("jira_") {
        return match param {
            "key" | "keys" | "issue_keys" | "parent" | "child" | "inward" | "outward"
            | "before" | "after" => Some(RefKind::Issue),
            "board_id" => Some(RefKind::Board),
            "sprint_id" => Some(RefKind::Sprint),
            _ => None,
        };
    }
    if !tool.starts_with("confluence_") {
        return None;
    }
    // `keys` holds space keys on `confluence_space_list` alone.
    if param == "keys" {
        return (tool == "confluence_space_list").then_some(RefKind::Space);
    }
    match param {
        "space" | "space_key" => Some(RefKind::Space),
        "blog_post_id" => Some(RefKind::BlogPost),
        "content_id" => Some(RefKind::Content),
        "id" if NOT_CONTENT_ID_TOOLS.contains(&tool) => None,
        "id" if tool.starts_with("confluence_blog_") => Some(RefKind::BlogPost),
        "id" if CONTENT_ID_TOOLS.contains(&tool) => Some(RefKind::Content),
        // Any other tool's `id` is a page or folder.
        "id" | "page_id" | "parent_id" | "target_id" => Some(RefKind::Page),
        _ => None,
    }
}

/// The sentence a parameter's description gains.
fn takes_url(kind: RefKind, list: bool) -> &'static str {
    match (kind, list) {
        (RefKind::Issue, false) => "Also takes the issue's URL.",
        (RefKind::Issue, true) => "Each may be an issue URL.",
        (RefKind::Space, false) => "Also takes a URL in the space.",
        (RefKind::Space, true) => "Each may be a URL in the space.",
        (RefKind::Page, _) => "Also takes its URL.",
        (RefKind::BlogPost, _) => "Also takes the blog post's URL.",
        (RefKind::Content, _) => "Also takes the page's or blog post's URL.",
        (RefKind::Board, _) => "Also takes the board's URL.",
        (RefKind::Sprint, _) => "Also takes a URL with `?sprint=`.",
    }
}

/// The JSON types a property schema allows: its `type`, a string or a list.
fn types(property: &JsonObject) -> Vec<&str> {
    match property.get("type") {
        Some(Value::String(t)) => vec![t.as_str()],
        Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Says in the description of each of `tool`'s key and ID parameters that it
/// takes a URL, and adds `string` to an integer one's types so a client may
/// send one.
pub fn describe_parameters(tool: &str, schema: &mut JsonObject) {
    let Some(Value::Object(properties)) = schema.get_mut("properties") else {
        return;
    };
    for (name, property) in properties.iter_mut() {
        let (Some(kind), Value::Object(property)) = (kind_of(tool, name), property) else {
            continue;
        };
        let list = types(property).contains(&"array");
        let sentence = takes_url(kind, list);
        let description = match property.get("description").and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => format!("{} {sentence}", text.trim_end()),
            _ => sentence.to_string(),
        };
        property.insert("description".to_string(), Value::String(description));
        let types = types(property);
        if types.contains(&"integer") && !types.contains(&"string") {
            let mut types: Vec<Value> = types.iter().map(|t| Value::from(*t)).collect();
            types.push(Value::from("string"));
            property.insert("type".to_string(), Value::Array(types));
        }
    }
}

/// Replaces each URL among `tool`'s key and ID arguments with the key or ID
/// it names, and returns the URLs.
///
/// An integer parameter (per `schema`) given a string gets a number. Other
/// arguments, and keys and IDs given bare, are left as they are.
///
/// # Errors
///
/// A URL that names no key or ID of the parameter's kind, as the message the
/// call is refused with.
pub fn resolve_arguments(
    tool: &str,
    schema: &JsonObject,
    arguments: Option<&mut JsonObject>,
) -> Result<Vec<Url>, String> {
    let mut urls = Vec::new();
    let Some(arguments) = arguments else {
        return Ok(urls);
    };
    let properties = schema.get("properties").and_then(Value::as_object);
    for (name, value) in arguments.iter_mut() {
        let Some(kind) = kind_of(tool, name) else {
            continue;
        };
        let integer = properties
            .and_then(|p| p.get(name))
            .and_then(Value::as_object)
            .is_some_and(|property| types(property).contains(&"integer"));
        let mut resolve_one = |value: &mut Value| -> Result<(), String> {
            let Value::String(input) = value else {
                return Ok(());
            };
            let resolved =
                resolve(kind, input).map_err(|e| format!("invalid parameter \"{name}\": {e:#}"))?;
            urls.extend(resolved.url);
            *value = match resolved.value.parse::<u64>() {
                Ok(number) if integer => Value::from(number),
                _ => Value::String(resolved.value),
            };
            Ok(())
        };
        match value {
            Value::Array(items) => items.iter_mut().try_for_each(&mut resolve_one)?,
            value => resolve_one(value)?,
        }
    }
    Ok(urls)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::mcp::server::JiraiyaServer;
    use serde_json::json;

    fn object(value: Value) -> JsonObject {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn kinds_follow_the_parameter_and_the_tool() {
        for (tool, param, kind) in [
            ("jira_read", "key", Some(RefKind::Issue)),
            ("jira_bulk_edit", "keys", Some(RefKind::Issue)),
            ("jira_sprint_add", "issue_keys", Some(RefKind::Issue)),
            ("jira_link_parent", "parent", Some(RefKind::Issue)),
            ("jira_link_create", "inward", Some(RefKind::Issue)),
            ("jira_issue_rank", "before", Some(RefKind::Issue)),
            ("jira_board_add", "after", Some(RefKind::Issue)),
            ("jira_board_issues", "board_id", Some(RefKind::Board)),
            ("jira_sprint_read", "sprint_id", Some(RefKind::Sprint)),
            ("jira_comment_edit", "comment_id", None),
            ("confluence_read", "id", Some(RefKind::Page)),
            ("confluence_folder_get", "id", Some(RefKind::Page)),
            ("confluence_blog_read", "id", Some(RefKind::BlogPost)),
            ("confluence_label_add", "id", Some(RefKind::Content)),
            ("confluence_template_read", "id", None),
            ("confluence_create", "space_key", Some(RefKind::Space)),
            ("confluence_space_list", "keys", Some(RefKind::Space)),
            ("confluence_copy", "parent_id", Some(RefKind::Page)),
            ("confluence_move", "target_id", Some(RefKind::Page)),
            (
                "confluence_task_list",
                "blog_post_id",
                Some(RefKind::BlogPost),
            ),
            (
                "confluence_watcher_add",
                "content_id",
                Some(RefKind::Content),
            ),
            ("confluence_comment_edit", "comment_id", None),
            ("atlassian_convert", "key", None),
            ("log_search", "id", None),
        ] {
            assert_eq!(kind_of(tool, param), kind, "{tool} {param}");
        }
    }

    /// Parameter names that hold a key or ID on some tool. Each one a Jira or
    /// Confluence tool has must take a URL ([`kind_of`]) unless [`NOT_URL`]
    /// lists it.
    const NAMES: [&str; 19] = [
        "key",
        "keys",
        "before",
        "after",
        "issue_keys",
        "id",
        "page_id",
        "parent",
        "parent_id",
        "child",
        "inward",
        "outward",
        "target_id",
        "content_id",
        "blog_post_id",
        "board_id",
        "sprint_id",
        "space",
        "space_key",
    ];

    /// Parameters named in [`NAMES`] that hold no issue, page, blog post,
    /// space, board or sprint.
    const NOT_URL: [(&str, &str); 1] = [("confluence_template_read", "id")];

    /// A new tool whose key or ID parameter does not take a URL fails here:
    /// name it in [`kind_of`], or list it in [`NOT_URL`] if it holds
    /// something else.
    #[test]
    fn every_key_or_id_parameter_takes_a_url() {
        let server = JiraiyaServer::new();
        let parameters: Vec<(&str, &String, &Value)> = server
            .tool_router
            .map
            .values()
            .flat_map(|route| {
                let tool: &str = route.attr.name.as_ref();
                route
                    .attr
                    .input_schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .map(move |(param, property)| (tool, param, property))
            })
            .collect();
        let missing: Vec<_> = parameters
            .iter()
            .filter(|(tool, param, _)| {
                (tool.starts_with("jira_") || tool.starts_with("confluence_"))
                    && NAMES.contains(&param.as_str())
                    && kind_of(tool, param).is_none()
                    && !NOT_URL.contains(&(tool, param.as_str()))
            })
            .collect();
        let mut described = 0;
        for (tool, param, property) in &parameters {
            if kind_of(tool, param).is_some() {
                let description = property["description"].as_str().unwrap_or_default();
                assert!(description.contains("URL"), "{tool} {param}: {description}");
                described += 1;
            }
        }
        assert!(missing.is_empty(), "{missing:#?}");
        assert!(described > 100, "{described}");
        for (tool, param) in NOT_URL {
            let route = &server.tool_router.map[tool];
            assert!(
                route.attr.input_schema["properties"].get(param).is_some(),
                "stale NOT_URL entry: {tool} {param}"
            );
        }
    }

    #[test]
    fn descriptions_gain_a_sentence_and_integers_take_strings() {
        let mut schema = object(json!({"properties": {
            "key": {"type": "string", "description": "JIRA issue key. "},
            "board_id": {"type": "integer", "format": "uint64"},
            "sprint_id": {"type": ["integer", "null"], "description": "Sprint ID."},
            "keys": {"type": ["array", "null"], "items": {"type": "string"}},
            "jql": {"type": "string", "description": "JQL."},
            "parent": {"anyOf": [{"type": "string"}], "description": "Parent."},
        }}));
        describe_parameters("jira_x", &mut schema);
        let p = &schema["properties"];
        assert_eq!(
            p["key"]["description"],
            "JIRA issue key. Also takes the issue's URL."
        );
        assert_eq!(p["board_id"]["description"], "Also takes the board's URL.");
        assert_eq!(p["board_id"]["type"], json!(["integer", "string"]));
        assert_eq!(p["sprint_id"]["type"], json!(["integer", "null", "string"]));
        assert_eq!(p["keys"]["description"], "Each may be an issue URL.");
        assert_eq!(p["jql"]["description"], "JQL.");
        // A property without a `type` gains the sentence and nothing else.
        assert_eq!(
            p["parent"]["description"],
            "Parent. Also takes the issue's URL."
        );
        assert!(p["parent"].get("type").is_none());
        // A schema without properties is left alone.
        let mut empty = JsonObject::new();
        describe_parameters("jira_x", &mut empty);
        assert!(empty.is_empty());
        // So is a property that is not an object.
        let mut odd = object(json!({"properties": {"key": true}}));
        describe_parameters("jira_x", &mut odd);
        assert_eq!(odd["properties"]["key"], true);
    }

    #[test]
    fn urls_in_arguments_become_keys_and_ids() {
        let schema = object(json!({"properties": {
            "board_id": {"type": ["integer", "string"]},
            "key": {"type": "string"},
        }}));
        let mut arguments = object(json!({
            "key": "https://example.atlassian.net/browse/PROJ-1",
            "board_id": "https://example.atlassian.net/jira/software/projects/P/boards/42",
            "issue_keys": ["PROJ-2", "https://example.atlassian.net/browse/PROJ-3", 7],
            "jql": "https://example.atlassian.net/browse/PROJ-9",
        }));
        let urls = resolve_arguments("jira_x", &schema, Some(&mut arguments)).unwrap();
        assert_eq!(
            Value::Object(arguments),
            json!({
                "key": "PROJ-1",
                "board_id": 42,
                "issue_keys": ["PROJ-2", "PROJ-3", 7],
                "jql": "https://example.atlassian.net/browse/PROJ-9",
            })
        );
        assert_eq!(urls.len(), 3);

        // A bare string ID for an integer parameter becomes a number too; a
        // bare non-number is left for the tool to refuse as before.
        let mut arguments = object(json!({"board_id": "42", "key": "PROJ-1"}));
        let urls = resolve_arguments("jira_x", &schema, Some(&mut arguments)).unwrap();
        assert_eq!(
            Value::Object(arguments),
            json!({"board_id": 42, "key": "PROJ-1"})
        );
        assert!(urls.is_empty());
        let mut arguments = object(json!({"board_id": "abc", "sprint_id": null}));
        resolve_arguments("jira_x", &schema, Some(&mut arguments)).unwrap();
        assert_eq!(
            Value::Object(arguments),
            json!({"board_id": "abc", "sprint_id": null})
        );

        assert!(resolve_arguments("jira_x", &schema, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_url_that_names_nothing_is_refused_with_the_parameter() {
        let schema = JsonObject::new();
        let mut arguments = object(json!({"id": "https://example.atlassian.net/wiki/home"}));
        let message =
            resolve_arguments("confluence_read", &schema, Some(&mut arguments)).unwrap_err();
        assert!(
            message.starts_with("invalid parameter \"id\": "),
            "{message}"
        );
        assert!(message.contains("names no page ID"), "{message}");
    }
}
