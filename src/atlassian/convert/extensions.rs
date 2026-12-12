//! Inline macros: `:extension[text]{…}` ↔ `inlineExtension`.
//!
//! The bracketed content is the macro's `text` attribute.  ADF gives the node
//! no text or content of its own: Confluence and JIRA refuse one that has
//! either.

use serde_json::{Map, Value};

use super::escape::{brackets_need_escape, escape_directive_text, unescape_directive_text};
use super::{maybe_push_local_id, AttrsRead, RenderOptions};
use crate::atlassian::adf::{is_editor_attr, AdfNode};
use crate::atlassian::attrs::{format_kv, format_quoted, format_single_quoted};
use crate::atlassian::directive::ParsedDirective;

/// The directive keys of the string attributes, and the attribute each holds.
const STRING_ATTRS: [(&str, &str); 2] = [("type", "extensionType"), ("key", "extensionKey")];

/// The value of a `params` attribute: the JSON it holds or, when it holds none,
/// the text itself, which validation then rejects.
fn parse_params(params: &str) -> Value {
    serde_json::from_str(params).unwrap_or_else(|_| params.into())
}

/// What a `:extension` with empty brackets reads ([`parse_inline_extension`]);
/// its `text` stands in for them.
const READS: AttrsRead = AttrsRead::keys(
    "inline extension",
    &["type", "key", "text", "params", "localId"],
);

/// What a `:extension` with content reads: not `text`, which the content is.
const WITH_CONTENT_READS: AttrsRead = AttrsRead {
    elsewhere: |name, flag| {
        (name == "text" && !flag)
            .then_some("leave the brackets empty, as in `:extension[]{type=… key=… text=…}`")
    },
    ..AttrsRead::keys("inline extension", &["type", "key", "params", "localId"])
};

/// What the `:extension` directive `d` reads.
pub(super) fn reads(d: &ParsedDirective) -> &'static AttrsRead {
    if d.content
        .as_deref()
        .is_some_and(|content| !content.is_empty())
    {
        &WITH_CONTENT_READS
    } else {
        &READS
    }
}

/// Reads the inline macro that a `:extension` directive describes.
pub(super) fn parse_inline_extension(d: &ParsedDirective) -> AdfNode {
    let attr = |key: &str| d.attrs.as_ref().and_then(|a| a.get(key));
    let mut attrs = Map::new();
    for (key, name) in STRING_ATTRS {
        if let Some(value) = attr(key) {
            attrs.insert(name.to_string(), value.into());
        }
    }
    // A `text` attribute stands in for empty content.
    let content = d.content.as_deref().filter(|content| !content.is_empty());
    let text = content
        .map(|content| unescape_directive_text(content).into_owned())
        .or_else(|| attr("text").map(str::to_string));
    if let Some(text) = text {
        attrs.insert("text".to_string(), text.into());
    }
    if let Some(params) = attr("params") {
        attrs.insert("parameters".to_string(), parse_params(params));
    }
    if let Some(local_id) = attr("localId") {
        attrs.insert("localId".to_string(), local_id.into());
    }
    let mut node = AdfNode::inline_extension("", "", None);
    node.attrs = Some(Value::Object(attrs));
    node
}

/// Writes an `inlineExtension` as a `:extension` directive.
///
/// Returns `false`, writing nothing, for one the directive cannot hold.
pub(super) fn render_inline_extension(
    node: &AdfNode,
    output: &mut String,
    opts: &RenderOptions,
) -> bool {
    let Some(attrs) = node.attrs.as_ref().and_then(Value::as_object) else {
        return false;
    };
    let writable = attrs.iter().all(|(key, value)| match key.as_str() {
        "extensionType" | "extensionKey" | "text" | "localId" => value.is_string(),
        "parameters" => value.is_object(),
        key => is_editor_attr(key),
    });
    let attr_text = attrs.get("text").and_then(Value::as_str);
    // Text beside the attributes, which earlier versions read from the
    // brackets, is written there and read back as the attribute.
    let spare_text = node.text.is_some() && attr_text.is_some();
    if !writable
        || spare_text
        || node.content.is_some()
        || node.local_id.is_some()
        || node.parameters.is_some()
        || !node.extra.is_empty()
    {
        return false;
    }

    let text = attr_text.or(node.text.as_deref());
    output.push_str(&format!(
        ":extension[{}]",
        escape_directive_text(text.unwrap_or(""))
    ));
    let mut parts = Vec::new();
    for (key, name) in STRING_ATTRS {
        if let Some(value) = attrs.get(name).and_then(Value::as_str) {
            parts.push(format_kv(key, value));
        }
    }
    if attr_text == Some("") {
        parts.push(format_quoted("text", ""));
    }
    if let Some(parameters) = attrs.get("parameters") {
        let json = parameters.to_string();
        // Single quotes keep the JSON readable.  Where it holds what could end
        // the syntax around the directive, only a double-quoted value can have
        // those characters escaped.
        parts.push(if json.contains('`') || brackets_need_escape(&json) {
            format_quoted("params", &json)
        } else {
            format_single_quoted("params", &json)
        });
    }
    if let Some(attrs) = node.attrs.as_ref() {
        maybe_push_local_id(attrs, &mut parts, opts);
    }
    output.push_str(&format!("{{{}}}", parts.join(" ")));
    true
}
