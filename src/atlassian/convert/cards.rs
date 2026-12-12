//! Smart link cards: `::card`, `::embed` and `:card` ↔ `blockCard`,
//! `embedCard` and `inlineCard`.
//!
//! A card is written with a directive only when the directive can hold every
//! attribute it has.  One that holds more is preserved as JSON, so that nothing
//! of it is lost.

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use super::escape::url_safe_in_bracket_content;
use super::{fmt_numeric_attr, maybe_push_local_id, parse_numeric_attr, AttrsRead, RenderOptions};
use crate::atlassian::adf::AdfNode;
use crate::atlassian::attrs::{format_kv, format_quoted, format_single_quoted};
use crate::atlassian::directive::ParsedDirective;

/// The layout of an embed card that names none.  Confluence and JIRA refuse an
/// embed card without a layout.
const DEFAULT_EMBED_LAYOUT: &str = "center";

/// How an attribute of a card is written.
#[derive(Clone, Copy)]
enum Kind {
    /// A string, as it is.
    Text,
    /// A number, an integer or a float as it was stored.
    Number,
    /// Any value, as JSON.
    Json,
}

/// The attributes of each card besides `url`, in the order they are written.
/// `localId` is written by the caller.
const BLOCK_CARD: &[(&str, Kind)] = &[
    ("layout", Kind::Text),
    ("width", Kind::Number),
    ("data", Kind::Json),
    ("datasource", Kind::Json),
];
const EMBED_CARD: &[(&str, Kind)] = &[
    ("layout", Kind::Text),
    ("originalHeight", Kind::Number),
    ("originalWidth", Kind::Number),
    ("width", Kind::Number),
];
const INLINE_CARD: &[(&str, Kind)] = &[("data", Kind::Json)];

fn attributes_of(node_type: &str) -> &'static [(&'static str, Kind)] {
    match node_type {
        "blockCard" => BLOCK_CARD,
        "embedCard" => EMBED_CARD,
        _ => INLINE_CARD,
    }
}

/// What the directive of each card reads ([`parse_card`]): its URL, the
/// attributes [`attributes_of`] gives, and a `localId`.
const BLOCK_CARD_READS: AttrsRead = AttrsRead::keys(
    "card",
    &["url", "layout", "width", "data", "datasource", "localId"],
);
const EMBED_CARD_READS: AttrsRead = AttrsRead::keys(
    "embed card",
    &[
        "url",
        "layout",
        "originalHeight",
        "originalWidth",
        "width",
        "localId",
    ],
);
const INLINE_CARD_READS: AttrsRead = AttrsRead::keys("inline card", &["url", "data", "localId"]);

/// What the directive of a card of `node_type` reads.
pub(super) fn reads(node_type: &str) -> &'static AttrsRead {
    match node_type {
        "blockCard" => &BLOCK_CARD_READS,
        "embedCard" => &EMBED_CARD_READS,
        _ => &INLINE_CARD_READS,
    }
}

/// Reads the card that a `::card`, `::embed` or `:card` directive describes, as
/// a node of `node_type`.
///
/// A number that is not one is kept as the text it is, for validation to
/// report; JSON that cannot be read is an error.
pub(super) fn parse_card(node_type: &str, d: &ParsedDirective) -> Result<AdfNode> {
    let attr = |key: &str| d.attrs.as_ref().and_then(|a| a.get(key));
    let mut attrs = Map::new();
    // The `url` attribute takes the place of a URL the brackets cannot hold.
    let url = attr("url").or_else(|| d.content.as_deref().filter(|c| !c.is_empty()));
    if let Some(url) = url {
        attrs.insert("url".to_string(), url.into());
    }
    for &(key, kind) in attributes_of(node_type) {
        let Some(value) = attr(key) else { continue };
        let value = match kind {
            Kind::Text => value.into(),
            Kind::Number => parse_numeric_attr(value).unwrap_or_else(|| value.into()),
            Kind::Json => serde_json::from_str(value).with_context(|| {
                format!("the `{key}` attribute of a card is not valid JSON: {value}")
            })?,
        };
        attrs.insert(key.to_string(), value);
    }
    if node_type == "embedCard" && !attrs.contains_key("layout") {
        attrs.insert("layout".to_string(), DEFAULT_EMBED_LAYOUT.into());
    }
    if let Some(local_id) = attr("localId") {
        attrs.insert("localId".to_string(), local_id.into());
    }
    Ok(AdfNode {
        node_type: node_type.to_string(),
        attrs: Some(Value::Object(attrs)),
        content: None,
        text: None,
        marks: None,
        local_id: None,
        parameters: None,
        extra: serde_json::Map::new(),
    })
}

/// Returns the attributes of a card that its directive can hold all of, or
/// `None` for one with an attribute the directive does not have, or of another
/// type than it writes.
fn writable_attrs(node: &AdfNode) -> Option<&Map<String, Value>> {
    let attrs = node.attrs.as_ref()?.as_object()?;
    let known = attributes_of(&node.node_type);
    let writable = attrs.iter().all(|(key, value)| match key.as_str() {
        "url" | "localId" => value.is_string(),
        key => known.iter().any(|&(name, kind)| {
            name == key
                && match kind {
                    Kind::Text => value.is_string(),
                    Kind::Number => value.is_number(),
                    Kind::Json => !value.is_null(),
                }
        }),
    });
    let bare = node.content.is_none()
        && node.text.is_none()
        && node.local_id.is_none()
        && node.parameters.is_none()
        && node.extra.is_empty();
    (writable && bare).then_some(attrs)
}

/// Writes the `[url]` of a card's directive, and returns the attributes that
/// follow it.
fn open_card(attrs: &Map<String, Value>, node_type: &str, output: &mut String) -> Vec<String> {
    let mut parts = Vec::new();
    match attrs.get("url").and_then(Value::as_str) {
        Some(url) if !url.is_empty() && url_safe_in_bracket_content(url) => {
            output.push('[');
            output.push_str(url);
            output.push(']');
        }
        // A URL the brackets cannot hold goes in an attribute.
        url => {
            output.push_str("[]");
            parts.extend(url.map(|url| format_quoted("url", url)));
        }
    }
    for &(key, kind) in attributes_of(node_type) {
        let Some(value) = attrs.get(key) else {
            continue;
        };
        parts.extend(match kind {
            Kind::Text => value.as_str().map(|text| format_kv(key, text)),
            Kind::Number => fmt_numeric_attr(value).map(|number| format!("{key}={number}")),
            // Between the brackets and emphasis of an inline card's line, only
            // a double-quoted value can have its delimiters escaped.
            Kind::Json if node_type == "inlineCard" => Some(format_quoted(key, &value.to_string())),
            Kind::Json => Some(format_single_quoted(key, &value.to_string())),
        });
    }
    parts
}

/// Writes a `blockCard` or `embedCard` as its leaf directive, without the
/// `localId`, which goes on the line below a block.
///
/// Returns `false`, writing nothing, for a card the directive cannot hold.
pub(super) fn render_block_card(node: &AdfNode, output: &mut String) -> bool {
    let Some(attrs) = writable_attrs(node) else {
        return false;
    };
    output.push_str(if node.node_type == "embedCard" {
        "::embed"
    } else {
        "::card"
    });
    let parts = open_card(attrs, &node.node_type, output);
    if !parts.is_empty() {
        output.push_str(&format!("{{{}}}", parts.join(" ")));
    }
    output.push('\n');
    true
}

/// Writes an `inlineCard` as a `:card` directive.
///
/// Returns `false`, writing nothing, for a card the directive cannot hold.
pub(super) fn render_inline_card(
    node: &AdfNode,
    output: &mut String,
    opts: &RenderOptions,
) -> bool {
    let Some(attrs) = writable_attrs(node) else {
        return false;
    };
    output.push_str(":card");
    let mut parts = open_card(attrs, &node.node_type, output);
    if let Some(attrs) = node.attrs.as_ref() {
        maybe_push_local_id(attrs, &mut parts, opts);
    }
    if !parts.is_empty() {
        output.push_str(&format!("{{{}}}", parts.join(" ")));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a card's directive reads, for its warnings, is what
    /// [`parse_card`] reads (rust-works/jiraiya#402).
    #[test]
    fn a_card_reads_its_url_attributes_and_local_id() {
        for node_type in ["blockCard", "embedCard", "inlineCard"] {
            let mut names = vec!["url"];
            names.extend(attributes_of(node_type).iter().map(|&(key, _)| key));
            names.push("localId");
            assert_eq!(reads(node_type).names, names, "{node_type}");
        }
    }
}
