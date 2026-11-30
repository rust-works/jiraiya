//! Refuses MCP tool arguments that the tool does not take.
//!
//! serde ignores a key a parameter struct does not declare, so a misspelled
//! option (`dryRun` for `dry_run`) used to be dropped and the call ran as if it
//! had not been given, performing the real write (rust-works/jiraiya#153).
//! [`JiraiyaServer`](super::server::JiraiyaServer) closes every tool's input
//! schema with [`close_input_schema`] when it registers the tools, and checks
//! each call's arguments against that same schema with
//! [`unknown_arguments_error`] before dispatching it. Doing both in one place
//! covers every tool, including ones added later, and keeps the advertised
//! schema and the runtime check from disagreeing.
//!
//! Only the top-level argument names are checked. Map-valued parameters
//! (`fields`, `set_fields`, ...) and free-form JSON ones are values of known
//! keys, so their contents stay open; typed nested objects deny unknown fields
//! through serde instead.

use rmcp::model::JsonObject;
use serde_json::Value;

/// MCP's reserved metadata key. It belongs on the request params, beside
/// `arguments`, but a client that puts it inside `arguments` is sending
/// protocol metadata rather than a misspelled parameter, so it is let through
/// (and ignored by serde, as before).
const META_KEY: &str = "_meta";

/// The JSON Schema keyword that closes an object to undeclared properties.
const ADDITIONAL_PROPERTIES: &str = "additionalProperties";

/// Keywords that let an object accept members its `properties` do not list,
/// or that build the schema from other schemas. A schema using any of them is
/// not a plain list of parameters, so it is left open.
const OPEN_KEYWORDS: [&str; 7] = [
    ADDITIONAL_PROPERTIES,
    "patternProperties",
    "anyOf",
    "oneOf",
    "allOf",
    "$ref",
    "not",
];

/// Declares `additionalProperties: false` on a tool's input schema, so
/// schema-validating clients refuse an unknown argument before calling.
///
/// A parameterless tool's schema (an object with no `properties`, as schemars
/// renders an empty struct) also gets an empty `properties`. A schema that
/// already says what to do with additional properties, or that uses a
/// combinator (`anyOf`, `$ref`, ...), as schemars renders a flattened enum, is
/// left as it is.
pub fn close_input_schema(schema: &mut JsonObject) {
    if OPEN_KEYWORDS
        .iter()
        .any(|keyword| schema.contains_key(*keyword))
    {
        return;
    }
    match schema.get("properties") {
        Some(Value::Object(_)) => {}
        None if schema.get("type") == Some(&Value::String("object".to_string())) => {
            schema.insert("properties".to_string(), Value::Object(JsonObject::new()));
        }
        _ => return,
    }
    schema.insert(ADDITIONAL_PROPERTIES.to_string(), Value::Bool(false));
}

/// Returns the error for any argument `schema` does not accept, or `None` when
/// every argument is known or the schema is open.
///
/// The message names each unknown argument, suggests the closest accepted
/// parameter when one is near, and lists the accepted parameters.
pub fn unknown_arguments_error(
    tool: &str,
    schema: &JsonObject,
    arguments: Option<&JsonObject>,
) -> Option<String> {
    if schema.get(ADDITIONAL_PROPERTIES) != Some(&Value::Bool(false)) {
        return None;
    }
    let accepted: Vec<&str> = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().map(String::as_str).collect())
        .unwrap_or_default();
    let unknown: Vec<&str> = arguments
        .into_iter()
        .flat_map(JsonObject::keys)
        .map(String::as_str)
        .filter(|name| *name != META_KEY && !accepted.contains(name))
        .collect();
    if unknown.is_empty() {
        return None;
    }

    let named: Vec<String> = unknown
        .iter()
        .map(|name| match closest_parameter(name, &accepted) {
            Some(suggestion) => format!("\"{name}\" (did you mean \"{suggestion}\"?)"),
            None => format!("\"{name}\""),
        })
        .collect();
    let noun = if unknown.len() == 1 {
        "parameter"
    } else {
        "parameters"
    };
    let accepted_list = if accepted.is_empty() {
        "this tool takes no parameters".to_string()
    } else {
        format!("accepted parameters: {}", accepted.join(", "))
    };
    Some(format!(
        "invalid parameters for {tool}: unknown {noun} {}; {accepted_list}",
        named.join(", ")
    ))
}

/// The accepted parameter `name` most likely meant: one equal to it ignoring
/// case, `_` and `-` (`dryRun`, `DRY-RUN` for `dry_run`), otherwise the nearest
/// by edit distance, if it is within a third of the name's length (at least 1,
/// at most 2).
fn closest_parameter<'a>(name: &str, accepted: &[&'a str]) -> Option<&'a str> {
    let wanted = normalize(name);
    if let Some(same) = accepted.iter().find(|a| normalize(a) == wanted) {
        return Some(same);
    }
    let limit = (wanted.chars().count() / 3).clamp(1, 2);
    accepted
        .iter()
        .map(|a| (edit_distance(&wanted, &normalize(a)), *a))
        .filter(|(distance, _)| *distance <= limit)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, a)| a)
}

/// Lowercases `name` and drops `_` and `-`, so naming conventions compare equal.
fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Edit distance between `a` and `b`, by characters: insertions, deletions,
/// substitutions and swaps of adjacent characters (`kye` for `key`) each count
/// one (optimal string alignment).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    // d[i][j] is the distance between the first i chars of a and j of b.
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[a.len()][b.len()]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> JsonObject {
        value.as_object().unwrap().clone()
    }

    fn closed(properties: &[&str]) -> JsonObject {
        let properties: serde_json::Map<String, Value> = properties
            .iter()
            .map(|p| ((*p).to_string(), json!({"type": "string"})))
            .collect();
        object(json!({
            "type": "object",
            "properties": properties,
            "additionalProperties": false,
        }))
    }

    #[test]
    fn close_input_schema_adds_additional_properties_false() {
        let mut schema = object(json!({"type": "object", "properties": {"key": {}}}));
        close_input_schema(&mut schema);
        assert_eq!(schema[ADDITIONAL_PROPERTIES], json!(false));
    }

    #[test]
    fn close_input_schema_keeps_an_explicit_choice() {
        let mut schema = object(json!({
            "type": "object",
            "properties": {},
            "additionalProperties": {"type": "string"},
        }));
        close_input_schema(&mut schema);
        assert_eq!(schema[ADDITIONAL_PROPERTIES], json!({"type": "string"}));
    }

    #[test]
    fn close_input_schema_closes_a_parameterless_tool() {
        let mut schema = object(json!({"type": "object", "title": "NoParams"}));
        close_input_schema(&mut schema);
        assert_eq!(schema["properties"], json!({}));
        assert_eq!(schema[ADDITIONAL_PROPERTIES], json!(false));
    }

    #[test]
    fn close_input_schema_leaves_a_combinator_schema_open() {
        for schema in [
            json!({"type": "object", "anyOf": [{"properties": {"a": {}}}]}),
            json!({"$ref": "#/$defs/Params"}),
            json!({"type": "object", "properties": []}),
            json!({"type": "object", "properties": {"a": {}}, "oneOf": [{"properties": {"b": {}}}]}),
            json!({"type": "object", "properties": {}, "patternProperties": {"^x-": {}}}),
            json!({"type": "array"}),
        ] {
            let mut schema = object(schema);
            close_input_schema(&mut schema);
            assert!(!schema.contains_key(ADDITIONAL_PROPERTIES), "{schema:?}");
        }
    }

    #[test]
    fn misspelled_dry_run_is_named_with_a_suggestion() {
        let schema = closed(&["space_key", "title", "dry_run"]);
        let args = object(json!({"space_key": "SPACE", "dryRun": true}));
        let message = unknown_arguments_error("confluence_create", &schema, Some(&args)).unwrap();
        assert_eq!(
            message,
            "invalid parameters for confluence_create: unknown parameter \"dryRun\" \
             (did you mean \"dry_run\"?); accepted parameters: dry_run, space_key, title"
        );
    }

    #[test]
    fn several_unknown_arguments_are_all_named() {
        let schema = closed(&["key", "summary"]);
        let args = object(json!({"key": "PROJ-1", "sumary": "x", "colour": "red"}));
        let message = unknown_arguments_error("jira_create", &schema, Some(&args)).unwrap();
        assert!(
            message
                .contains("unknown parameters \"colour\", \"sumary\" (did you mean \"summary\"?);"),
            "{message}"
        );
    }

    #[test]
    fn known_arguments_meta_and_no_arguments_pass() {
        let schema = closed(&["key"]);
        let args = object(json!({"key": "PROJ-1", "_meta": {"progressToken": 1}}));
        assert_eq!(unknown_arguments_error("t", &schema, Some(&args)), None);
        assert_eq!(unknown_arguments_error("t", &schema, None), None);
        assert_eq!(
            unknown_arguments_error("t", &schema, Some(&JsonObject::new())),
            None
        );
    }

    #[test]
    fn an_open_schema_accepts_anything() {
        let schema = object(json!({"type": "object", "properties": {"key": {}}}));
        let args = object(json!({"anything": 1}));
        assert_eq!(unknown_arguments_error("t", &schema, Some(&args)), None);
    }

    #[test]
    fn a_tool_without_parameters_says_so() {
        let schema =
            object(json!({"type": "object", "properties": {}, "additionalProperties": false}));
        let args = object(json!({"verbose": true}));
        let message =
            unknown_arguments_error("atlassian_auth_status", &schema, Some(&args)).unwrap();
        assert!(
            message.ends_with("unknown parameter \"verbose\"; this tool takes no parameters"),
            "{message}"
        );
    }

    #[test]
    fn closest_parameter_matches_naming_conventions() {
        let accepted = ["dry_run", "issue_type"];
        assert_eq!(closest_parameter("dryRun", &accepted), Some("dry_run"));
        assert_eq!(closest_parameter("DRY-RUN", &accepted), Some("dry_run"));
        assert_eq!(
            closest_parameter("issueType", &accepted),
            Some("issue_type")
        );
    }

    #[test]
    fn closest_parameter_uses_edit_distance_within_a_limit() {
        let accepted = ["summary", "key", "id"];
        assert_eq!(closest_parameter("sumary", &accepted), Some("summary"));
        assert_eq!(closest_parameter("summmray", &accepted), Some("summary"));
        assert_eq!(closest_parameter("kye", &accepted), Some("key"));
        // Too far from anything: no suggestion rather than a misleading one.
        assert_eq!(closest_parameter("colour", &accepted), None);
        assert_eq!(closest_parameter("x", &accepted), None);
    }

    #[test]
    fn edit_distance_counts_insertions_deletions_and_substitutions() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("abc", ""), 3);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("same", "same"), 0);
        assert_eq!(edit_distance("kye", "key"), 1);
        assert_eq!(edit_distance("ab", "ba"), 1);
    }
}
