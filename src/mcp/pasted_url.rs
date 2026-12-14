//! Key and ID parameters that also take a URL (rust-works/jiraiya#440).
//!
//! Rather than a parser on each tool's parameter struct, they are handled
//! once, in [`JiraiyaServer`](super::server::JiraiyaServer), as `profile` and
//! `instance` are (see [`super::call_target`]):
//!
//! - [`kind_of`] names, for a tool and parameter, what the parameter holds:
//!   by the parameter's name, and for a Confluence `id` by the tool;
//!   `NESTED` names the fields of the objects in a list parameter that hold
//!   one (rust-works/jiraiya#524);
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
//! knows (`key`, `keys`, `issue_keys`, `before`, `page_id`, `page_ids`, `space_key`, `board_id`,
//! `project`, `filter_id`, ...) takes URLs with no change. One with another
//! name, or a Confluence `id`, is added to [`kind_of`], and one inside the
//! objects of a list to `NESTED`; a test fails until it is.

use rmcp::model::JsonObject;
use serde_json::Value;
use url::Url;

use crate::atlassian::pasted_url::{resolve, RefKind};

/// Confluence tools whose `id` is a page or a blog post (with `blog: true`).
const CONTENT_ID_TOOLS: [&str; 16] = [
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
    "confluence_likes",
    "confluence_status_clear",
    "confluence_status_get",
    "confluence_status_list",
    "confluence_status_set",
];

/// Confluence tools whose `id` names something other than a page, folder or
/// blog post.
const NOT_CONTENT_ID_TOOLS: [&str; 3] = [
    "confluence_template_read",
    "confluence_template_update",
    "confluence_template_delete",
];

/// The keys held by a field of the objects in a list parameter: the tool, the
/// parameter, the field and what it holds.
const NESTED: [(&str, &str, &str, RefKind); 7] = [
    ("jira_bulk_create", "issues", "project", RefKind::Project),
    ("jira_bulk_create", "links", "inward", RefKind::Issue),
    ("jira_bulk_create", "links", "outward", RefKind::Issue),
    ("jira_filter_create", "share", "project", RefKind::Project),
    ("jira_filter_create", "editors", "project", RefKind::Project),
    ("jira_filter_update", "share", "project", RefKind::Project),
    ("jira_filter_update", "editors", "project", RefKind::Project),
];

/// The `NESTED` fields of `tool`: parameter, field and kind.
fn nested_of(tool: &str) -> impl Iterator<Item = (&'static str, &'static str, RefKind)> + '_ {
    NESTED
        .iter()
        .filter(move |(name, ..)| *name == tool)
        .map(|&(_, param, field, kind)| (param, field, kind))
}

/// The name in `$defs` of the objects list parameter `param` holds.
fn item_definition<'a>(schema: &'a JsonObject, param: &str) -> Option<&'a str> {
    schema
        .get("properties")?
        .get(param)?
        .get("items")?
        .get("$ref")?
        .as_str()?
        .strip_prefix("#/$defs/")
}

/// What parameter `param` of `tool` holds, if it is a key or ID that may be
/// given as a URL.
#[must_use]
pub fn kind_of(tool: &str, param: &str) -> Option<RefKind> {
    if tool.starts_with("jira_") {
        // The key of a project that does not exist yet.
        if tool == "jira_project_create" && param == "key" {
            return None;
        }
        return match param {
            "key" | "keys" | "issue" | "issue_keys" | "current_issue_key" | "parent" | "child"
            | "inward" | "outward" | "before" | "after" => Some(RefKind::Issue),
            "board_id" if tool == "jira_board_delete" => Some(RefKind::OwnBoard),
            "board_id" | "with_board_id" => Some(RefKind::Board),
            // `move_to` also takes `next` and `backlog`, which are no URLs
            // and so are left as they are.
            "sprint_id" | "with_sprint_id" | "move_to" => Some(RefKind::Sprint),
            "filter_id" => Some(RefKind::Filter),
            "dashboard_id" => Some(RefKind::Dashboard),
            "project" if matches!(tool, "jira_project_delete" | "jira_project_archive") => {
                Some(RefKind::OwnProject)
            }
            "project" | "projects" | "shared_with" => Some(RefKind::Project),
            "page_id" => Some(RefKind::Page),
            _ => None,
        };
    }
    if matches!(tool, "atlassian_search" | "atlassian_activity") {
        return match param {
            "project" => Some(RefKind::Project),
            "space" => Some(RefKind::Space),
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
        "ids" if tool == "confluence_views" => Some(RefKind::Content),
        // The page or blog post a comment is on.
        "page_id" if matches!(tool, "confluence_comment_edit" | "confluence_comment_reply") => {
            Some(RefKind::Content)
        }
        "id" if NOT_CONTENT_ID_TOOLS.contains(&tool) => None,
        "id" if tool.starts_with("confluence_blog_") => Some(RefKind::BlogPost),
        "id" if CONTENT_ID_TOOLS.contains(&tool) => Some(RefKind::Content),
        // Any other tool's `id` is a page or folder, and so is what
        // `confluence_stale_pages` looks `under`.
        "id" | "page_id" | "page_ids" | "parent_id" | "target_id" | "homepage_id" | "under" => {
            Some(RefKind::Page)
        }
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
        (RefKind::Content, false) => "Also takes the page's or blog post's URL.",
        (RefKind::Content, true) => "Each may be a page or blog post URL.",
        (RefKind::Board, _) => "Also takes the board's URL.",
        (RefKind::OwnBoard, _) => "Also takes the board's own URL, not one of something on it.",
        (RefKind::Sprint, _) => "Also takes a URL with `?sprint=`.",
        (RefKind::Filter, _) => "Also takes the filter's URL.",
        (RefKind::Dashboard, _) => "Also takes the dashboard's URL.",
        (RefKind::Project, false) => "Also takes the project's URL.",
        (RefKind::Project, true) => "Each may be a project URL.",
        (RefKind::OwnProject, _) => {
            "Also takes the project's own URL, not one of something inside it."
        }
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

/// Adds `sentence` to the end of a property's description.
fn append(property: &mut JsonObject, sentence: &str) {
    let description = match property.get("description").and_then(Value::as_str) {
        // Said already: two parameters may hold the same objects.
        Some(text) if text.ends_with(sentence) => return,
        Some(text) if !text.trim().is_empty() => format!("{} {sentence}", text.trim_end()),
        _ => sentence.to_string(),
    };
    property.insert("description".to_string(), Value::String(description));
}

/// Says in the description of each of `tool`'s key and ID parameters (and
/// `NESTED` fields) that it takes a URL, and adds `string` to an integer
/// one's types so a client may send one.
pub fn describe_parameters(tool: &str, schema: &mut JsonObject) {
    for (param, field, kind) in nested_of(tool) {
        let Some(definition) = item_definition(schema, param).map(str::to_owned) else {
            continue;
        };
        let property = schema
            .get_mut("$defs")
            .and_then(|definitions| definitions.get_mut(&definition))
            .and_then(|definition| definition.get_mut("properties"))
            .and_then(|properties| properties.get_mut(field));
        if let Some(Value::Object(property)) = property {
            append(property, takes_url(kind, false));
        }
    }
    let Some(Value::Object(properties)) = schema.get_mut("properties") else {
        return;
    };
    for (name, property) in properties.iter_mut() {
        let (Some(kind), Value::Object(property)) = (kind_of(tool, name), property) else {
            continue;
        };
        let list = types(property).contains(&"array");
        append(property, takes_url(kind, list));
        let types = types(property);
        if types.contains(&"integer") && !types.contains(&"string") {
            let mut types: Vec<Value> = types.iter().map(|t| Value::from(*t)).collect();
            types.push(Value::from("string"));
            property.insert("type".to_string(), Value::Array(types));
        }
    }
}

/// Replaces `value`, if it is a URL, with the key or ID of `kind` it names
/// (a number when `integer`), keeping the URL in `urls`. `name` is where the
/// value is, for the message.
fn resolve_value(
    kind: RefKind,
    name: &str,
    integer: bool,
    value: &mut Value,
    urls: &mut Vec<Url>,
) -> Result<(), String> {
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
}

/// Replaces each URL among `tool`'s key and ID arguments (and `NESTED`
/// fields) with the key or ID it names, and returns the URLs.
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
        let mut resolve_one =
            |value: &mut Value| resolve_value(kind, name, integer, value, &mut urls);
        match value {
            Value::Array(items) => items.iter_mut().try_for_each(&mut resolve_one)?,
            value => resolve_one(value)?,
        }
    }
    for (param, field, kind) in nested_of(tool) {
        let Some(Value::Array(items)) = arguments.get_mut(param) else {
            continue;
        };
        for (i, item) in items.iter_mut().enumerate() {
            if let Some(value) = item.get_mut(field) {
                let name = format!("{param}[{i}].{field}");
                resolve_value(kind, &name, false, value, &mut urls)?;
            }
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
            ("jira_board_delete", "board_id", Some(RefKind::OwnBoard)),
            ("jira_board_versions", "board_id", Some(RefKind::Board)),
            ("jira_board_compare", "with_board_id", Some(RefKind::Board)),
            ("jira_epic_progress", "keys", Some(RefKind::Issue)),
            ("jira_epic_progress", "project", Some(RefKind::Project)),
            ("jira_epic_progress", "board_id", Some(RefKind::Board)),
            ("jira_sprint_read", "sprint_id", Some(RefKind::Sprint)),
            ("jira_sprint_swap", "with_sprint_id", Some(RefKind::Sprint)),
            ("jira_sprint_close", "move_to", Some(RefKind::Sprint)),
            ("jira_comment_edit", "comment_id", None),
            ("jira_filter_get", "filter_id", Some(RefKind::Filter)),
            ("jira_search", "filter_id", Some(RefKind::Filter)),
            ("jira_search", "project", Some(RefKind::Project)),
            ("jira_project_delete", "project", Some(RefKind::OwnProject)),
            ("jira_project_archive", "project", Some(RefKind::OwnProject)),
            ("jira_project_restore", "project", Some(RefKind::Project)),
            ("jira_user_assignable", "projects", Some(RefKind::Project)),
            ("jira_attachment_download", "filter", None),
            ("confluence_read", "id", Some(RefKind::Page)),
            ("confluence_folder_get", "id", Some(RefKind::Page)),
            ("confluence_whiteboard_get", "id", Some(RefKind::Page)),
            ("confluence_database_get", "id", Some(RefKind::Page)),
            ("confluence_smart_link_get", "id", Some(RefKind::Page)),
            ("confluence_smart_link_create", "embed_url", None),
            ("confluence_blog_read", "id", Some(RefKind::BlogPost)),
            ("confluence_label_add", "id", Some(RefKind::Content)),
            ("confluence_template_read", "id", None),
            ("confluence_template_update", "id", None),
            ("confluence_template_delete", "id", None),
            ("confluence_views", "ids", Some(RefKind::Content)),
            ("confluence_stale_pages", "under", Some(RefKind::Page)),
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
            ("confluence_comment_edit", "page_id", Some(RefKind::Content)),
            (
                "confluence_comment_reply",
                "page_id",
                Some(RefKind::Content),
            ),
            ("atlassian_search", "project", Some(RefKind::Project)),
            ("atlassian_search", "space", Some(RefKind::Space)),
            ("atlassian_search", "query", None),
            ("atlassian_activity", "project", Some(RefKind::Project)),
            ("atlassian_activity", "space", Some(RefKind::Space)),
            ("atlassian_activity", "since", None),
            ("atlassian_convert", "key", None),
            ("log_search", "id", None),
        ] {
            assert_eq!(kind_of(tool, param), kind, "{tool} {param}");
        }
    }

    #[test]
    fn a_project_delete_takes_only_the_url_of_the_project_itself() {
        let inside = "https://example.atlassian.net/jira/software/projects/NEW/issues/NEW-1";
        let mut arguments = object(json!({"project": inside, "confirm": true}));
        let message = resolve_arguments(
            "jira_project_delete",
            &object(json!({})),
            Some(&mut arguments),
        )
        .unwrap_err();
        assert!(message.contains("not the project's own URL"), "{message}");
        let mut arguments =
            object(json!({"project": "https://example.atlassian.net/projects/NEW"}));
        resolve_arguments(
            "jira_project_delete",
            &object(json!({})),
            Some(&mut arguments),
        )
        .unwrap();
        assert_eq!(arguments["project"], "NEW");
    }

    #[test]
    fn a_board_delete_takes_only_the_url_of_the_board_itself() {
        let board = "https://example.atlassian.net/jira/software/projects/P/boards/7";
        let schema = object(json!({"properties": {"board_id": {"type": ["integer", "string"]}}}));
        for inside in [
            format!("{board}?selectedIssue=P-1"),
            "https://example.atlassian.net/wiki/spaces/S/boards/7".to_string(),
        ] {
            let mut arguments = object(json!({"board_id": inside, "confirm": true}));
            let message =
                resolve_arguments("jira_board_delete", &schema, Some(&mut arguments)).unwrap_err();
            assert!(message.contains("not the board's own URL"), "{message}");
        }
        let mut arguments = object(json!({"board_id": board}));
        resolve_arguments("jira_board_delete", &schema, Some(&mut arguments)).unwrap();
        assert_eq!(arguments["board_id"], 7);
    }

    /// Parameter names that hold a key or ID on some tool. Each one a Jira or
    /// Confluence tool has must take a URL ([`kind_of`]) unless [`NOT_URL`]
    /// lists it.
    const NAMES: [&str; 28] = [
        "project",
        "projects",
        "filter",
        "filter_id",
        "key",
        "keys",
        "before",
        "after",
        "issue_keys",
        "id",
        "page_id",
        "page_ids",
        "homepage_id",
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
        "ids",
        "under",
        "shared_with",
    ];

    /// Parameters named in [`NAMES`] that hold no issue, page, blog post,
    /// space, board, sprint, filter or project.
    const NOT_URL: [(&str, &str); 6] = [
        ("confluence_space_create", "key"),
        ("jira_project_create", "key"),
        ("confluence_template_read", "id"),
        ("confluence_template_update", "id"),
        ("confluence_template_delete", "id"),
        // A filename filter.
        ("jira_attachment_download", "filter"),
    ];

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

    /// A new tool whose list parameter holds objects with a key or ID fails
    /// here: name the field in `NESTED`.
    #[test]
    fn every_key_or_id_field_of_a_definition_takes_a_url() {
        let server = JiraiyaServer::new();
        let mut covered = 0;
        for route in server.tool_router.map.values() {
            let tool: &str = route.attr.name.as_ref();
            if !(tool.starts_with("jira_") || tool.starts_with("confluence_")) {
                continue;
            }
            let schema = &route.attr.input_schema;
            let Some(definitions) = schema.get("$defs").and_then(Value::as_object) else {
                continue;
            };
            for (definition, body) in definitions {
                let fields = body.get("properties").and_then(Value::as_object);
                for (field, property) in fields.into_iter().flatten() {
                    // A restriction's `identifier` and the like are not named.
                    if !NAMES.contains(&field.as_str()) {
                        continue;
                    }
                    let params: Vec<&str> = schema["properties"]
                        .as_object()
                        .unwrap()
                        .keys()
                        .map(String::as_str)
                        .filter(|param| item_definition(schema, param) == Some(definition))
                        .collect();
                    assert!(!params.is_empty(), "{tool} {definition}.{field}");
                    for param in params {
                        assert!(
                            nested_of(tool).any(|(p, f, _)| p == param && f == field),
                            "missing: {tool} {param}[].{field}"
                        );
                        covered += 1;
                    }
                    let description = property["description"].as_str().unwrap_or_default();
                    assert_eq!(
                        description.matches("URL").count(),
                        1,
                        "{tool} {definition}.{field}: {description}"
                    );
                }
            }
        }
        // Every entry names a field a tool has.
        assert_eq!(covered, NESTED.len());
    }

    #[test]
    fn list_objects_without_the_field_are_left_alone() {
        for schema in [
            // `share` refers to no definition, and `editors` to a malformed one.
            json!({"properties": {
                "share": {"items": {"type": "object"}},
                "editors": {"items": {"$ref": 5}},
            }}),
            // The definition referred to is missing, or lacks the field.
            json!({
                "properties": {
                    "share": {"items": {"$ref": "#/$defs/Gone"}},
                    "editors": {"items": {"$ref": "#/$defs/Other"}},
                },
                "$defs": {"Other": {"properties": {"group": {"type": "string"}}}},
            }),
        ] {
            let mut described = object(schema.clone());
            describe_parameters("jira_filter_create", &mut described);
            assert_eq!(Value::Object(described), schema);
        }
    }

    #[test]
    fn urls_in_list_objects_become_keys() {
        let schema = JsonObject::new();
        let mut arguments = object(json!({
            "share": [
                {"project": "https://example.atlassian.net/browse/PROJ", "role": "Developers"},
                {"group": "https://example.atlassian.net/browse/OTHER"},
                {"project": "BARE"},
                {"project": null},
                "https://example.atlassian.net/browse/OTHER",
            ],
            "editors": null,
        }));
        let urls = resolve_arguments("jira_filter_update", &schema, Some(&mut arguments)).unwrap();
        assert_eq!(
            Value::Object(arguments),
            json!({
                "share": [
                    {"project": "PROJ", "role": "Developers"},
                    {"group": "https://example.atlassian.net/browse/OTHER"},
                    {"project": "BARE"},
                    {"project": null},
                    "https://example.atlassian.net/browse/OTHER",
                ],
                "editors": null,
            })
        );
        assert_eq!(urls.len(), 1);

        let mut arguments = object(json!({
            "issues": [{"project": "https://example.atlassian.net/projects/PROJ"}],
            "links": [{
                "inward": "an-alias",
                "outward": "https://example.atlassian.net/browse/PROJ-2",
            }],
        }));
        let urls = resolve_arguments("jira_bulk_create", &schema, Some(&mut arguments)).unwrap();
        assert_eq!(
            Value::Object(arguments),
            json!({
                "issues": [{"project": "PROJ"}],
                "links": [{"inward": "an-alias", "outward": "PROJ-2"}],
            })
        );
        assert_eq!(urls.len(), 2);

        let mut arguments = object(json!({"editors": [
            {"project": "P"},
            {"project": "https://example.atlassian.net/jira/your-work"},
        ]}));
        let message =
            resolve_arguments("jira_filter_create", &schema, Some(&mut arguments)).unwrap_err();
        assert!(
            message.starts_with("invalid parameter \"editors[1].project\": "),
            "{message}"
        );
        assert!(message.contains("names no project key"), "{message}");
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

    #[test]
    fn jira_pick_resolves_current_issue_key_and_project_urls() {
        assert_eq!(
            kind_of("jira_pick", "current_issue_key"),
            Some(RefKind::Issue)
        );
        assert_eq!(kind_of("jira_pick", "project"), Some(RefKind::Project));

        let schema = JsonObject::new();
        let mut arguments = object(json!({
            "current_issue_key": "https://example.atlassian.net/browse/PROJ-42",
            "project": "https://example.atlassian.net/jira/software/projects/PROJ/boards/1",
        }));
        let urls = resolve_arguments("jira_pick", &schema, Some(&mut arguments)).unwrap();
        assert_eq!(
            Value::Object(arguments),
            json!({
                "current_issue_key": "PROJ-42",
                "project": "PROJ",
            })
        );
        assert_eq!(urls.len(), 2);
    }
}
