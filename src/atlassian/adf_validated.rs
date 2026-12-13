//! Type-system enforcement of "validated once before send" for ADF documents.
//!
//! This module ties together:
//! - the upstream-faithful schema validator from
//!   [`crate::atlassian::adf_schema`] (introduced by ADR-0003), and
//! - a [`ValidatedAdfDocument`] newtype whose only fallible constructor runs
//!   that validator.
//!
//! Every API send signature in [`crate::atlassian::client`] and
//! [`crate::atlassian::confluence_api`] accepts `&ValidatedAdfDocument`
//! rather than `&AdfDocument`, which makes "I forgot to validate" a compile
//! error rather than the opaque HTTP 500 from Confluence that motivates
//! issue #714.
//!
//! A document inside a Jira field value that is sent as it is does not pass
//! through that type; `check_value_schema` checks it instead, and
//! `fill_value_local_ids` gives it the `localId`s Jira requires.
//!
//! See ADR-0005 for the wiring rationale and the per-`(parent, child)` hint
//! table surfaced through [`AdfValidationError`]'s `Display` impl.

use std::ops::Deref;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_hints;
use crate::atlassian::adf_schema::{validate_document, AdfSchemaViolation};
use crate::atlassian::attachment_refs::{AttachmentRefs, UnembeddedAttachments};
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::document::markdown_body;

/// A 1-based position in the original JFM markdown source.
///
/// Columns are counted in Unicode scalar values (chars), not bytes, so the
/// reported column matches what an editor's cursor shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLocation {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column (counted in chars).
    pub column: usize,
}

/// Human-facing context resolved for a single violation: the offending node's
/// type, a short excerpt of its text (for Ctrl-F recovery), and — when the
/// original JFM source is available — the 1-based `line:column` of that text.
///
/// Populated by [`AdfValidationError::enriched`]; a [`ViolationContext`] with
/// all-`None` fields means the violation's path could not be resolved to a
/// node carrying text (so nothing extra is printed for it).
#[derive(Debug, Clone, PartialEq, Default)]
struct ViolationContext {
    /// The offending node's `node_type` (e.g. `"text"`, `"paragraph"`).
    node_type: Option<String>,
    /// A short, display-truncated excerpt of the offending run's text.
    excerpt: Option<String>,
    /// 1-based `line:column` of the offending text in the JFM source, when a
    /// source was supplied and the excerpt could be located in it.
    location: Option<SourceLocation>,
}

/// Maximum number of chars shown in a violation's text excerpt before it is
/// truncated with an ellipsis. Long enough to identify the run, short enough
/// to keep the message on one line.
const EXCERPT_MAX_CHARS: usize = 60;

/// Resolves the [`AdfNode`] at `path` (an index path from the document root),
/// or `None` if the path runs off the tree.
fn node_at_path<'a>(doc: &'a AdfDocument, path: &[usize]) -> Option<&'a AdfNode> {
    let mut children = doc.content.as_slice();
    let mut found: Option<&AdfNode> = None;
    for &idx in path {
        let node = children.get(idx)?;
        found = Some(node);
        children = node.content.as_deref().unwrap_or(&[]);
    }
    found
}

/// Concatenates the text of a node and its inline descendants, stopping once
/// [`EXCERPT_MAX_CHARS`] worth of characters have been collected. Used to give
/// block-level violations (which have no `.text` of their own) a locator drawn
/// from their first inline content.
fn collect_text(node: &AdfNode) -> String {
    let mut out = String::new();
    gather_text(node, &mut out);
    out
}

fn gather_text(node: &AdfNode, out: &mut String) {
    if out.chars().count() >= EXCERPT_MAX_CHARS {
        return;
    }
    if let Some(text) = &node.text {
        out.push_str(text);
    }
    if let Some(children) = &node.content {
        for child in children {
            gather_text(child, out);
            if out.chars().count() >= EXCERPT_MAX_CHARS {
                return;
            }
        }
    }
}

/// Truncates `s` to at most [`EXCERPT_MAX_CHARS`] chars, appending `…` when it
/// was shortened. Operates on char boundaries so it never splits a codepoint.
fn truncate_excerpt(s: &str) -> String {
    if s.chars().count() <= EXCERPT_MAX_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(EXCERPT_MAX_CHARS).collect();
    out.push('…');
    out
}

/// Converts a byte offset in `source` to a 1-based `line:column`.
fn offset_to_line_col(source: &str, byte_offset: usize) -> SourceLocation {
    let mut line = 1;
    let mut column = 1;
    for (idx, ch) in source.char_indices() {
        if idx >= byte_offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    SourceLocation { line, column }
}

/// Locates `needle` (an ADF text-node value) in the JFM `source` and returns
/// its 1-based `line:column`.
///
/// The ADF text is the source run with inline markup stripped (e.g. a code
/// span's backticks are gone), so it is a substring of the source and a direct
/// search lands on the offending run. Reports the **first** occurrence; the
/// excerpt printed alongside disambiguates when the same text repeats.
fn locate_in_source(source: &str, needle: &str) -> Option<SourceLocation> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let byte_offset = source.find(needle)?;
    Some(offset_to_line_col(source, byte_offset))
}

/// Resolves the display context for one violation against `doc` (offending node
/// + excerpt) and, when `source` is `Some`, its `line:column` in the source.
fn resolve_context(
    violation: &AdfSchemaViolation,
    doc: &AdfDocument,
    source: Option<&str>,
) -> ViolationContext {
    let Some(node) = node_at_path(doc, violation.path()) else {
        return ViolationContext::default();
    };
    let node_type = Some(node.node_type.clone());

    let full_text = match &node.text {
        Some(text) => text.clone(),
        None => collect_text(node),
    };
    let full_text = full_text.trim();
    if full_text.is_empty() {
        return ViolationContext {
            node_type,
            ..ViolationContext::default()
        };
    }

    let location = source.and_then(|src| locate_in_source(src, full_text));
    ViolationContext {
        node_type,
        excerpt: Some(truncate_excerpt(full_text)),
        location,
    }
}

/// What keeps an [`AdfDocument`] from being sent: one or more nesting
/// violations discovered when validating it against the upstream content
/// model, or `attachment:` references that nothing embedded.
//
// `Eq` is intentionally not derived: `AdfSchemaViolation::InvalidAttr`
// carries an `AttrProblem` whose `OutOfRangeF` variant holds `f64`, which
// does not implement `Eq`. `PartialEq` is sufficient for all uses.
#[derive(Debug, Clone, PartialEq)]
pub struct AdfValidationError {
    /// All violations found, in document order.
    pub violations: Vec<AdfSchemaViolation>,
    /// Resolved per-violation source context, parallel to `violations` when
    /// present. Empty when the error was built without a document to resolve
    /// against (e.g. a hand-constructed error in a test); populated by
    /// [`Self::enriched`] so [`Display`](std::fmt::Display) can point at the
    /// offending source location. See issue #1087.
    contexts: Vec<ViolationContext>,
    /// The `attachment:` references the document would add (issue #915).
    pub unembedded: Option<UnembeddedAttachments>,
}

impl AdfValidationError {
    /// Builds an error from `violations` with no resolved source context.
    ///
    /// Use `Self::enriched` to attach the offending node/excerpt/location.
    #[must_use]
    pub fn new(violations: Vec<AdfSchemaViolation>) -> Self {
        Self {
            violations,
            contexts: Vec::new(),
            unembedded: None,
        }
    }

    /// Resolves each violation's ADF path against `doc` (capturing the
    /// offending node type and a text excerpt) and, when `source` is `Some`,
    /// maps that excerpt to a 1-based `line:column` in the original JFM.
    ///
    /// This turns an opaque ADF index path (e.g. `/38/4/0/1`) into an
    /// actionable message that names the offending run and, for JFM-sourced
    /// documents, where to find it (issue #1087).
    #[must_use]
    fn enriched(mut self, doc: &AdfDocument, source: Option<&str>) -> Self {
        self.contexts = self
            .violations
            .iter()
            .map(|v| resolve_context(v, doc, source))
            .collect();
        self
    }
}

impl std::fmt::Display for AdfValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Build the full message in a String first, then emit it with a
        // single `write!`. That collapses several formatter-`?` branches into
        // one, which keeps coverage tools from flagging each `writeln!` /
        // `write!` site as a partially-covered branch.
        let mut out = String::new();
        for (i, v) in self.violations.iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            let path = v
                .path()
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join("/");
            match v {
                AdfSchemaViolation::DisallowedChild {
                    child_type,
                    parent_type,
                    ..
                } => {
                    out.push_str(&format!(
                        "invalid ADF nesting — `{child_type}` cannot be a child of `{parent_type}` at /{path}.\n",
                    ));
                    let hint = hint_for(parent_type, child_type).map_or_else(
                        || {
                            format!(
                                "hint: restructure the document so `{child_type}` is not a direct child of `{parent_type}`.",
                            )
                        },
                        |h| format!("hint: {h}"),
                    );
                    out.push_str(&hint);
                }
                AdfSchemaViolation::Arity { .. } => {
                    out.push_str(&format!("invalid ADF nesting — {v}.\n"));
                    out.push_str(
                        "hint: adjust the number of children to match the schema's quantifier.",
                    );
                }
                AdfSchemaViolation::MissingText { .. } => {
                    out.push_str(&format!("invalid ADF node — {v}.\n"));
                    out.push_str("hint: give the node its `text`, or remove the node.");
                }
                AdfSchemaViolation::MissingAttr { .. } | AdfSchemaViolation::InvalidAttr { .. } => {
                    out.push_str(&format!("invalid ADF attribute — {v}.\n"));
                    out.push_str("hint: fix the offending attribute on the node before retrying.");
                }
                AdfSchemaViolation::DisallowedMark { .. }
                | AdfSchemaViolation::InvalidMarkAttr { .. } => {
                    out.push_str(&format!("invalid ADF mark — {v}.\n"));
                    match adf_hints::hint_for(v) {
                        Some(hint) => out.push_str(&format!("hint: {hint}.")),
                        None => {
                            out.push_str(
                                "hint: remove or correct the offending mark before retrying.",
                            );
                        }
                    }
                }
                AdfSchemaViolation::ForbiddenMarkCombination { inline_index, .. } => {
                    out.push_str(&format!("invalid ADF mark combination — {v}.\n"));
                    out.push_str(if inline_index.is_some() {
                        "hint: ADF does not allow these marks on the same text — the `code` (monospace) mark only combines with a link; split the run so each piece carries a single style (e.g. drop the backticks or the surrounding bold/italic)."
                    } else {
                        "hint: a paragraph or heading takes an alignment or an indentation, not both; keep one."
                    });
                }
                AdfSchemaViolation::RepeatedMark { .. } => {
                    out.push_str(&format!("invalid ADF mark — {v}.\n"));
                    out.push_str(
                        "hint: keep one mark of each type (only `annotation` may repeat): of two that differ, Confluence keeps the last and Jira the first, and two alignments or indentations make Confluence answer 500.",
                    );
                }
            }
            if let Some(ctx) = self.contexts.get(i) {
                append_context(&mut out, ctx);
            }
        }
        if let Some(unembedded) = &self.unembedded {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&unembedded.to_string());
        }
        f.write_str(&out)
    }
}

/// Appends the resolved source location and offending-text excerpt for one
/// violation, each on its own indented line, when they are known.
fn append_context(out: &mut String, ctx: &ViolationContext) {
    if let Some(loc) = &ctx.location {
        out.push_str(&format!("\n  at line {}, column {}", loc.line, loc.column));
    }
    if let Some(excerpt) = &ctx.excerpt {
        out.push_str(&format!("\n  in text: {excerpt:?}"));
    }
}

impl std::error::Error for AdfValidationError {}

/// Returns the actionable hint for a known forbidden parent → child pair, or
/// `None` when the pair is forbidden by the schema but we have no hand-written
/// remediation guidance for it. The hint table covers the high-traffic
/// combinations called out in issue #714 plus other known-painful cases; the
/// generic fallback in [`AdfValidationError`]'s `Display` impl covers
/// everything else.
fn hint_for(parent: &str, child: &str) -> Option<&'static str> {
    HINTS
        .iter()
        .find(|(p, c, _)| *p == parent && *c == child)
        .map(|(_, _, h)| *h)
}

const HINTS: &[(&str, &str, &str)] = &[
    (
        "panel",
        "expand",
        "invert the nesting (put the panel inside the expand) or use siblings.",
    ),
    (
        "panel",
        "nestedExpand",
        "invert the nesting (put the panel inside the expand) or use siblings.",
    ),
    (
        "panel",
        "panel",
        "panels cannot nest; use siblings or convert one to a blockquote.",
    ),
    (
        "expand",
        "expand",
        "expands cannot nest directly; consider a single expand with sectioned headings.",
    ),
    (
        "expand",
        "nestedExpand",
        "use a plain `expand` at the inner level only inside table cells or layout columns.",
    ),
    (
        "nestedExpand",
        "expand",
        "nestedExpand cannot contain another expand; flatten the structure.",
    ),
    (
        "nestedExpand",
        "nestedExpand",
        "nestedExpand cannot nest; use siblings.",
    ),
    (
        "nestedExpand",
        "panel",
        "move the panel outside the nestedExpand or replace it with a blockquote.",
    ),
    (
        "tableCell",
        "expand",
        "use a `nestedExpand` inside table cells; `expand` is only valid at the top level or inside layout columns.",
    ),
    (
        "tableHeader",
        "expand",
        "use a `nestedExpand` inside table headers; `expand` is only valid at the top level or inside layout columns.",
    ),
    (
        "tableCell",
        "panel",
        "panels are not allowed inside table cells; move the panel outside the table.",
    ),
    (
        "tableHeader",
        "panel",
        "panels are not allowed inside table headers; move the panel outside the table.",
    ),
    (
        "layoutSection",
        "layoutSection",
        "layout sections cannot nest; use sibling sections.",
    ),
    (
        "layoutColumn",
        "layoutSection",
        "a layout column cannot contain another layout section; flatten the structure.",
    ),
    (
        "blockquote",
        "blockquote",
        "blockquotes cannot nest; use a single blockquote with paragraph siblings.",
    ),
    (
        "blockquote",
        "panel",
        "move the panel outside the blockquote.",
    ),
    (
        "blockquote",
        "expand",
        "move the expand outside the blockquote.",
    ),
    (
        "listItem",
        "panel",
        "panels cannot appear inside list items; place the panel outside the list.",
    ),
    (
        "listItem",
        "expand",
        "expands cannot appear inside list items; place the expand outside the list.",
    ),
];

/// Returns `Ok(())` if `doc` has no nesting violations, else an
/// [`AdfValidationError`] listing every violation found.
///
/// Borrows `doc`; use [`ValidatedAdfDocument::try_new`] when the goal is to
/// produce a validated wrapper rather than just check.
///
/// # Errors
///
/// Returns [`AdfValidationError`] when the document violates one or more
/// allowed-children rules in the upstream content model.
pub fn validate(doc: &AdfDocument) -> Result<(), AdfValidationError> {
    validate_with_source(doc, None)
}

/// Like [`validate`], but source-aware.
///
/// Keeps `source` (the JFM markdown `doc` was converted from, when applicable)
/// so any violation is reported with the offending run's 1-based `line:column`.
/// Pass `None` when there is no JFM source (e.g. ADF-format input). See issue
/// #1087.
///
/// # Errors
///
/// Returns [`AdfValidationError`] when the document violates one or more
/// allowed-children rules in the upstream content model.
pub fn validate_with_source(
    doc: &AdfDocument,
    source: Option<&str>,
) -> Result<(), AdfValidationError> {
    let violations = validate_document(doc);
    if violations.is_empty() {
        Ok(())
    } else {
        Err(AdfValidationError::new(violations).enriched(doc, source))
    }
}

/// Calls `check` on each ADF document, an object whose `type` is `doc`,
/// anywhere in `value`: a field value, or a request body of Jira's own shape.
/// With each comes the `fieldId` of the entry it is in, which a bulk edit's
/// `editedFieldsInput` names its fields by. A document is not searched for
/// further ones.
///
/// # Errors
///
/// As `check`.
pub(crate) fn for_each_document(
    value: &Value,
    check: &mut impl FnMut(Option<&str>, &Value) -> Result<()>,
) -> Result<()> {
    visit_documents(value, None, check)
}

/// [`for_each_document`] below an entry of the field `field`.
fn visit_documents(
    value: &Value,
    field: Option<&str>,
    check: &mut impl FnMut(Option<&str>, &Value) -> Result<()>,
) -> Result<()> {
    match value {
        Value::Object(members) if members.get("type").and_then(Value::as_str) == Some("doc") => {
            check(field, value)
        }
        Value::Object(members) => {
            let field = members.get("fieldId").and_then(Value::as_str).or(field);
            members
                .values()
                .try_for_each(|member| visit_documents(member, field, check))
        }
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| visit_documents(item, field, check)),
        _ => Ok(()),
    }
}

/// Refuses `value`, which is sent as it is rather than as a
/// [`ValidatedAdfDocument`], when a document anywhere in it could not be made
/// into one for breaking the schema (issue #914). The value is not changed: a
/// missing task or decision `localId` is not held against it, so send it
/// through [`fill_value_local_ids`] (issue #939).
///
/// `held` is what the value is written over, such as what its field holds now;
/// none for new content. A site can hold documents the schema refuses, so a
/// held document may be sent back, as it is held or with its `localId`s filled
/// in, and an edited one may break the schema in the ways the held ones do, no
/// more often.
///
/// `attachment:` references are not looked at: see [`AttachmentRefs`].
///
/// # Errors
///
/// When a document is not ADF, or breaks the schema in a way `held` does not.
pub(crate) fn check_value_schema(value: &Value, held: &[Value]) -> Result<()> {
    let mut held_documents = Vec::new();
    for held in held {
        for_each_document(held, &mut |_, document| {
            held_documents.push(document.clone());
            Ok(())
        })?;
    }
    // The ways the held documents break the schema, each as often as they do.
    let mut allowed: Vec<AdfSchemaViolation> = held_documents
        .iter()
        .filter_map(|document| parse_for_validation(document).ok())
        .flat_map(|document| validate_document(&document))
        .map(|violation| violation.without_place())
        .collect();
    // The held documents as they are sent back: a document that is not ADF
    // passes only for being one of them.
    let filled: Vec<Value> = held_documents
        .iter()
        .map(|document| {
            let mut document = document.clone();
            fill_value_local_ids(&mut document);
            document
        })
        .collect();
    for_each_document(value, &mut |field, document| {
        if held_documents.contains(document) || filled.contains(document) {
            return Ok(());
        }
        let checked = parse_for_validation(document)
            .context("Not a valid ADF document")
            .and_then(|document| {
                let mut added = validate_document(&document);
                added.retain(|violation| {
                    let violation = violation.without_place();
                    match allowed.iter().position(|held| *held == violation) {
                        Some(found) => {
                            allowed.swap_remove(found);
                            false
                        }
                        None => true,
                    }
                });
                if added.is_empty() {
                    Ok(())
                } else {
                    Err(AdfValidationError::new(added)
                        .enriched(&document, None)
                        .into())
                }
            });
        match field {
            Some(field) => checked.with_context(|| format!("The field `{field}` cannot be sent")),
            None => checked,
        }
    })
}

/// The document `value` holds, as [`ValidatedAdfDocument::try_new`] validates
/// it.
fn parse_for_validation(value: &Value) -> serde_json::Result<AdfDocument> {
    let mut document = AdfDocument::deserialize(value)?;
    fill_missing_local_ids(&mut document);
    Ok(document)
}

/// Converts JFM markdown to a validated ADF document, keeping the source
/// available so any validation failure can be reported with its origin.
///
/// On success this is equivalent to
/// `ValidatedAdfDocument::try_new(markdown_to_adf(source)?)`. On a schema
/// violation the returned error is enriched with the offending text excerpt
/// and its 1-based `line:column` in `source`, so callers get an actionable
/// message instead of a bare ADF index path (issue #1087).
///
/// # Errors
///
/// Returns an error if the document violates the ADF content model. (The
/// markdown-to-ADF step itself is infallible in practice but its `Result` is
/// propagated for forward compatibility.)
pub fn markdown_to_validated_adf(source: &str) -> Result<ValidatedAdfDocument> {
    let doc = markdown_to_adf(source)?;
    Ok(ValidatedAdfDocument::try_new_with_source(
        doc,
        Some(source),
    )?)
}

/// Like [`markdown_to_validated_adf`], for a surface that takes a body alone
/// (a comment or a description): a whole JFM document loses its frontmatter
/// first, instead of having it sent as text.
pub fn body_to_validated_adf(input: &str) -> Result<ValidatedAdfDocument> {
    markdown_to_validated_adf(&markdown_body(input)?)
}

/// The node types whose `localId` Jira requires and Confluence does not.
const LOCAL_ID_NODES: [&str; 4] = ["taskList", "taskItem", "decisionList", "decisionItem"];

/// Gives each task or decision list or item without a `localId` the id `""`.
///
/// This covers every such node in `doc`, at any depth, whose `localId` is
/// missing or null; `""` is the placeholder the JFM converter writes.
/// [`ValidatedAdfDocument::try_new`] does this to every document it wraps, so
/// a dry run calls it to show what a write would send.
///
/// Confluence stores a task written in storage format without a task id as
/// `"localId": null` and returns it so; it accepts any of these nodes without
/// an id and assigns one. Jira refuses such a node, but takes `""`, and so
/// does Confluence (issue rust-works/jiraiya#312). An id already present is
/// left as it is.
pub fn fill_missing_local_ids(doc: &mut AdfDocument) {
    fill_missing_local_ids_in(&mut doc.content);
}

/// [`fill_missing_local_ids`] over `nodes` and their descendants.
fn fill_missing_local_ids_in(nodes: &mut [AdfNode]) {
    for node in nodes {
        if LOCAL_ID_NODES.contains(&node.node_type.as_str()) {
            if matches!(node.attrs, None | Some(serde_json::Value::Null)) {
                node.attrs = Some(serde_json::json!({}));
            }
            if let Some(serde_json::Value::Object(attrs)) = &mut node.attrs {
                let id = attrs.entry("localId").or_insert(serde_json::Value::Null);
                if id.is_null() {
                    *id = serde_json::Value::String(String::new());
                }
            }
        }
        if let Some(content) = &mut node.content {
            fill_missing_local_ids_in(content);
        }
    }
}

/// [`fill_missing_local_ids`] for each document anywhere in `value`, a field
/// value or a request body of Jira's own shape, found as [`for_each_document`]
/// finds them (issue #939). Nothing else in `value` is changed, so what a
/// document holds that [`AdfDocument`] does not model is still sent.
pub(crate) fn fill_value_local_ids(value: &mut Value) {
    match value {
        Value::Object(members) if members.get("type").and_then(Value::as_str) == Some("doc") => {
            fill_json_content(value);
        }
        Value::Object(members) => members.values_mut().for_each(fill_value_local_ids),
        Value::Array(items) => items.iter_mut().for_each(fill_value_local_ids),
        _ => {}
    }
}

/// [`fill_value_local_ids`] over the content of `parent`, a document or a
/// node, and its descendants.
fn fill_json_content(parent: &mut Value) {
    let Some(Value::Array(nodes)) = parent.get_mut("content") else {
        return;
    };
    for node in nodes {
        let takes_id = node
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| LOCAL_ID_NODES.contains(&kind));
        if let Some(members) = node.as_object_mut().filter(|_| takes_id) {
            let attrs = members.entry("attrs").or_insert(Value::Null);
            if attrs.is_null() {
                *attrs = Value::Object(serde_json::Map::new());
            }
            if let Value::Object(attrs) = attrs {
                let id = attrs.entry("localId").or_insert(Value::Null);
                if id.is_null() {
                    *id = Value::String(String::new());
                }
            }
        }
        fill_json_content(node);
    }
}

/// An [`AdfDocument`] that has passed nesting validation against the
/// upstream content model.
///
/// Constructing one is the only way to satisfy the type signatures of the
/// API send functions in [`crate::atlassian::client`] and
/// [`crate::atlassian::confluence_api`]. This makes "I forgot to validate"
/// a compile error rather than a runtime opaque-500 error.
///
/// It also keeps an `attachment:` image that nothing embedded from being sent
/// as a broken external one (see [`crate::atlassian::attachment_refs`]).
///
/// `Deref<Target = AdfDocument>` and a delegated `Serialize` impl let
/// callers continue to use the validated document anywhere a `&AdfDocument`
/// or serialized JSON value is needed.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedAdfDocument(AdfDocument);

impl ValidatedAdfDocument {
    /// Validates `doc` against the upstream ADF content model and wraps it
    /// on success, filling in any missing task or decision `localId` first
    /// (see [`Self::try_new_with_source`]).
    ///
    /// # Errors
    ///
    /// Returns [`AdfValidationError`] if `doc` contains any disallowed
    /// nesting per the schema in [`crate::atlassian::adf_schema`], or an
    /// `attachment:` reference.
    pub fn try_new(doc: AdfDocument) -> Result<Self, AdfValidationError> {
        Self::try_new_with_source(doc, None)
    }

    /// Like [`Self::try_new`], but keeps `source` (the JFM markdown `doc` was
    /// converted from, when applicable) so a validation failure reports the
    /// offending run's 1-based `line:column`. Pass `None` when there is no JFM
    /// source (e.g. ADF-format input). See issue #1087.
    ///
    /// Before validating, a task or decision list or item whose `localId` is
    /// missing or null is given `""`: Confluence assigns an id to such a node,
    /// but Jira refuses one without (issue rust-works/jiraiya#312).
    ///
    /// # Errors
    ///
    /// Returns [`AdfValidationError`] if `doc` contains any disallowed nesting
    /// per the schema in [`crate::atlassian::adf_schema`], or an `attachment:`
    /// reference.
    pub fn try_new_with_source(
        doc: AdfDocument,
        source: Option<&str>,
    ) -> Result<Self, AdfValidationError> {
        Self::try_new_over(doc, source, &AttachmentRefs::default())
    }

    /// Like [`Self::try_new_with_source`], for a write over content that holds
    /// the `attachment:` references in `stored`: `doc` may keep them, and is
    /// refused only for one more than they are.
    ///
    /// # Errors
    ///
    /// Returns [`AdfValidationError`] if `doc` contains any disallowed nesting
    /// per the schema in [`crate::atlassian::adf_schema`], or a reference that
    /// `stored` does not.
    pub fn try_new_over(
        mut doc: AdfDocument,
        source: Option<&str>,
        stored: &AttachmentRefs,
    ) -> Result<Self, AdfValidationError> {
        fill_missing_local_ids(&mut doc);
        let violations = validate_document(&doc);
        let unembedded = AttachmentRefs::of_doc(&doc).check(stored).err();
        if violations.is_empty() && unembedded.is_none() {
            Ok(Self(doc))
        } else {
            let mut error = AdfValidationError::new(violations).enriched(&doc, source);
            error.unembedded = unembedded;
            Err(error)
        }
    }

    /// Returns a trivially-valid empty document without invoking the
    /// validator. Useful for tests and for code paths that need an
    /// "unset" placeholder.
    #[must_use]
    pub fn empty() -> Self {
        Self(AdfDocument::new())
    }

    /// Test-only constructor that wraps `doc` *without* running the
    /// validator.
    ///
    /// Reserved for tests that need to drive a send function with an
    /// intentionally-invalid document — for example, the HTTP-500 diagnosis
    /// path tests in [`crate::atlassian::confluence_api`] which assert the
    /// post-response diagnoser fires when a violation slips past the local
    /// validator.
    ///
    /// **Never use in production code.** Production callers must go through
    /// [`Self::try_new`] so validation is guaranteed.
    #[cfg(test)]
    #[must_use]
    pub fn trust(doc: AdfDocument) -> Self {
        Self(doc)
    }
}

impl Deref for ValidatedAdfDocument {
    type Target = AdfDocument;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for ValidatedAdfDocument {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf::AdfNode;

    fn doc(nodes: Vec<AdfNode>) -> AdfDocument {
        AdfDocument {
            version: 1,
            doc_type: "doc".to_string(),
            content: nodes,
        }
    }

    #[test]
    fn try_new_accepts_clean_document() {
        let d = doc(vec![AdfNode::paragraph(vec![AdfNode::text("ok")])]);
        let v = ValidatedAdfDocument::try_new(d).unwrap();
        assert_eq!(v.content.len(), 1);
    }

    #[test]
    fn try_new_rejects_panel_with_expand() {
        // Issue #714 reproducer. Since arity checking landed in #733, an
        // empty `expand` (and the panel that lacks any valid children)
        // also generate Arity violations — assertion is on the
        // disallowed-child case, the one the user cares about.
        let d = doc(vec![AdfNode::panel(
            "info",
            vec![AdfNode::expand(None, vec![])],
        )]);
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        assert!(err.violations.iter().any(|v| matches!(
            v,
            AdfSchemaViolation::DisallowedChild { child_type, parent_type, .. }
                if child_type == "expand" && parent_type == "panel"
        )));
    }

    #[test]
    fn try_new_rejects_table_cell_with_expand() {
        let d = doc(vec![AdfNode::table(vec![AdfNode::table_row(vec![
            AdfNode::table_cell(vec![AdfNode::expand(None, vec![])]),
        ])])]);
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        assert!(err.violations.iter().any(|v| matches!(
            v,
            AdfSchemaViolation::DisallowedChild { child_type, parent_type, .. }
                if child_type == "expand" && parent_type == "tableCell"
        )));
    }

    #[test]
    fn try_new_allows_expand_inside_layout_column() {
        // The expand needs ≥1 child, so the document is composed
        // accordingly.
        let inner = || AdfNode::paragraph(vec![AdfNode::text("x")]);
        let column = || AdfNode::layout_column(50, vec![AdfNode::expand(None, vec![inner()])]);
        let d = doc(vec![AdfNode::layout_section(vec![column(), column()])]);
        assert!(ValidatedAdfDocument::try_new(d).is_ok());
    }

    #[test]
    fn empty_is_trivially_valid() {
        let v = ValidatedAdfDocument::empty();
        assert!(v.content.is_empty());
    }

    #[test]
    fn serializes_as_inner_adf() {
        let d = doc(vec![AdfNode::paragraph(vec![AdfNode::text("hello")])]);
        let v = ValidatedAdfDocument::try_new(d.clone()).unwrap();
        let v_json = serde_json::to_string(&v).unwrap();
        let d_json = serde_json::to_string(&d).unwrap();
        assert_eq!(v_json, d_json);
    }

    #[test]
    fn deref_exposes_inner_fields() {
        let d = doc(vec![AdfNode::paragraph(vec![])]);
        let v = ValidatedAdfDocument::try_new(d).unwrap();
        assert_eq!(v.version, 1);
        assert_eq!(v.doc_type, "doc");
    }

    #[test]
    fn error_display_includes_path_and_hint_for_known_pair() {
        let d = doc(vec![AdfNode::panel(
            "info",
            vec![AdfNode::expand(None, vec![])],
        )]);
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
        // adf_schema's path is index-only from the document root; the
        // panel sits at /0 and its expand child at /0/0.
        assert!(msg.contains("at /0/0"));
        assert!(msg.contains("hint: invert the nesting"));
    }

    #[test]
    fn error_display_falls_back_to_generic_hint_for_unknown_pair() {
        // `paragraph → table` is forbidden by the schema but is not in our
        // hand-written hint table; the generic fallback should still give
        // the user something actionable.
        let d = doc(vec![AdfNode::paragraph(vec![AdfNode::table(vec![])])]);
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`table` cannot be a child of `paragraph`"));
        assert!(msg.contains("hint: restructure the document"));
    }

    #[test]
    fn error_display_separates_multiple_violations() {
        let d = doc(vec![
            AdfNode::panel("info", vec![AdfNode::expand(None, vec![])]),
            AdfNode::blockquote(vec![AdfNode::panel("note", vec![])]),
        ]);
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        assert!(err.violations.len() >= 2);
        let msg = err.to_string();
        // Two violations imply a blank-line separator (two consecutive
        // newlines) between them.
        assert!(msg.contains("\n\n"));
    }

    // ── Display arms for non-nesting variant kinds ────────────────────
    //
    // Each variant kind in `AdfSchemaViolation` produces a different
    // `AdfValidationError` Display section (nesting / arity / attr / mark).
    // Cover the attr and mark sections directly by constructing the
    // error rather than going through the validator.

    #[test]
    fn error_display_for_missing_attr_violation() {
        let err = AdfValidationError::new(vec![AdfSchemaViolation::MissingAttr {
            node_type: "panel".to_string(),
            attr_name: "panelType".to_string(),
            path: vec![0],
        }]);
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF attribute"), "got: {msg}");
        assert!(msg.contains("'panelType'"), "got: {msg}");
        assert!(msg.contains("hint:"), "got: {msg}");
    }

    #[test]
    fn error_display_for_invalid_attr_violation() {
        use crate::atlassian::adf_attr_schema::AttrProblem;
        let err = AdfValidationError::new(vec![AdfSchemaViolation::InvalidAttr {
            node_type: "heading".to_string(),
            attr_name: "level".to_string(),
            problem: AttrProblem::OutOfRange {
                lo: 1,
                hi: 6,
                actual: 7,
            },
            path: vec![0],
        }]);
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF attribute"), "got: {msg}");
        assert!(msg.contains("'heading.level'"), "got: {msg}");
    }

    #[test]
    fn error_display_for_disallowed_mark_violation() {
        let err = AdfValidationError::new(vec![AdfSchemaViolation::DisallowedMark {
            mark_type: "code".to_string(),
            parent_type: "heading".to_string(),
            inline_index: Some(0),
            path: vec![0],
        }]);
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF mark"), "got: {msg}");
        assert!(msg.contains("'code' mark"), "got: {msg}");
        assert!(msg.contains("hint: remove or correct"), "got: {msg}");
    }

    /// A mark the hints know of is given their advice, not the general one.
    #[test]
    fn error_display_for_a_disallowed_mark_gives_its_hint() {
        let err = AdfValidationError::new(vec![AdfSchemaViolation::DisallowedMark {
            mark_type: "strong".to_string(),
            parent_type: "mention".to_string(),
            inline_index: Some(0),
            path: vec![0, 0],
        }]);
        let msg = err.to_string();
        assert!(
            msg.contains("hint: this inline node takes only an `annotation` mark"),
            "got: {msg}"
        );
        assert!(!msg.contains("remove or correct"), "got: {msg}");
        assert!(msg.ends_with("around it."), "got: {msg}");
    }

    #[test]
    fn a_text_node_without_text_is_refused() {
        let doc = |text: serde_json::Value| {
            let mut node = serde_json::json!({"type": "text"});
            if !text.is_null() {
                node["text"] = text;
            }
            serde_json::from_value::<AdfDocument>(serde_json::json!({
                "version": 1, "type": "doc",
                "content": [{"type": "paragraph", "content": [node]}]
            }))
            .unwrap()
        };
        let err = ValidatedAdfDocument::try_new(doc(serde_json::Value::Null)).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(
                "invalid ADF node — ADF schema violation at /0/0: 'text' node has no 'text'"
            ),
            "got: {msg}"
        );
        assert!(msg.contains("hint: give the node its `text`"), "got: {msg}");
        // Both products take empty text.
        ValidatedAdfDocument::try_new(doc(serde_json::json!(""))).unwrap();
    }

    #[test]
    fn error_display_for_forbidden_mark_combination() {
        let err = AdfValidationError::new(vec![AdfSchemaViolation::ForbiddenMarkCombination {
            mark_type: "strong".to_string(),
            conflicts_with: "code".to_string(),
            parent_type: "paragraph".to_string(),
            inline_index: Some(0),
            path: vec![0, 0],
        }]);
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF mark combination"), "got: {msg}");
        assert!(
            msg.contains("'strong' mark cannot be combined with 'code' mark"),
            "got: {msg}"
        );
        assert!(msg.contains("hint:"), "got: {msg}");
    }

    #[test]
    fn error_display_for_block_mark_combination() {
        let err = AdfValidationError::new(vec![AdfSchemaViolation::ForbiddenMarkCombination {
            mark_type: "alignment".to_string(),
            conflicts_with: "indentation".to_string(),
            parent_type: "heading".to_string(),
            inline_index: None,
            path: vec![0],
        }]);
        let msg = err.to_string();
        assert!(
            msg.contains(
                "'alignment' mark cannot be combined with 'indentation' mark on one 'heading'"
            ),
            "got: {msg}"
        );
        assert!(
            msg.contains("hint: a paragraph or heading takes an alignment or an indentation"),
            "got: {msg}"
        );
    }

    #[test]
    fn error_display_for_repeated_mark() {
        let err = AdfValidationError::new(vec![AdfSchemaViolation::RepeatedMark {
            mark_type: "link".to_string(),
            parent_type: "paragraph".to_string(),
            inline_index: Some(1),
            path: vec![0, 1],
        }]);
        let msg = err.to_string();
        assert!(
            msg.contains("'link' mark appears more than once on one inline node in 'paragraph'"),
            "got: {msg}"
        );
        assert!(
            msg.contains("hint: keep one mark of each type"),
            "got: {msg}"
        );
    }

    #[test]
    fn try_new_rejects_strong_plus_code_text() {
        // Issue #1047 reproducer at the validator boundary: a paragraph whose
        // text carries both `strong` and `code` is rejected before send.
        let text = AdfNode {
            node_type: "text".to_string(),
            attrs: None,
            content: None,
            text: Some("x".to_string()),
            marks: Some(vec![
                crate::atlassian::adf::AdfMark::strong(),
                crate::atlassian::adf::AdfMark::code(),
            ]),
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let d = doc(vec![AdfNode::paragraph(vec![text])]);
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        assert!(err.violations.iter().any(|v| matches!(
            v,
            AdfSchemaViolation::ForbiddenMarkCombination { mark_type, conflicts_with, .. }
                if mark_type == "strong" && conflicts_with == "code"
        )));
    }

    #[test]
    fn error_display_for_invalid_mark_attr_violation() {
        use crate::atlassian::adf_attr_schema::AttrProblem;
        let err = AdfValidationError::new(vec![AdfSchemaViolation::InvalidMarkAttr {
            mark_type: "link".to_string(),
            attr_name: "href".to_string(),
            problem: AttrProblem::BadFormat {
                reason: "not a valid URL",
            },
            inline_index: Some(0),
            path: vec![0],
        }]);
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF mark"), "got: {msg}");
        assert!(msg.contains("'link' mark"), "got: {msg}");
    }

    // ── Source-location enrichment (issue #1087) ──────────────────────

    #[test]
    fn offset_to_line_col_counts_chars_not_bytes() {
        // "éx" sits on line 3; `é` is two bytes but one column, so `x` must be
        // reported at column 2, not 3.
        let src = "ab\ncd\néx";
        assert_eq!(
            offset_to_line_col(src, 0),
            SourceLocation { line: 1, column: 1 }
        );
        assert_eq!(
            offset_to_line_col(src, 6),
            SourceLocation { line: 3, column: 1 } // é
        );
        assert_eq!(
            offset_to_line_col(src, 8),
            SourceLocation { line: 3, column: 2 } // x
        );
    }

    #[test]
    fn locate_in_source_reports_first_occurrence() {
        let loc = locate_in_source("hello\nworld foo", "foo").unwrap();
        assert_eq!(loc, SourceLocation { line: 2, column: 7 });
        assert!(locate_in_source("no match here", "absent").is_none());
        // A needle that is only whitespace trims to empty and locates nothing.
        assert!(locate_in_source("some text", "   ").is_none());
    }

    #[test]
    fn collect_text_stops_at_the_excerpt_budget() {
        // A block node whose *own* text already fills the budget, plus a child:
        // gathering the child enters `gather_text` with a full buffer (the
        // entry guard), and the post-child loop guard also fires — so the
        // trailing child text is never appended.
        let long = "a".repeat(EXCERPT_MAX_CHARS + 5);
        let mut node = AdfNode::paragraph(vec![AdfNode::text("SHOULD_NOT_APPEAR")]);
        node.text = Some(long);
        let gathered = collect_text(&node);
        assert!(gathered.chars().count() >= EXCERPT_MAX_CHARS);
        assert!(!gathered.contains("SHOULD_NOT_APPEAR"), "got: {gathered}");
    }

    #[test]
    fn resolve_context_returns_empty_for_off_tree_path() {
        // A violation whose path runs off the tree resolves to no node, so no
        // excerpt or location is attached.
        let d = doc(vec![AdfNode::paragraph(vec![AdfNode::text("hi")])]);
        let violation = AdfSchemaViolation::DisallowedChild {
            child_type: "x".to_string(),
            parent_type: "y".to_string(),
            path: vec![9, 9],
        };
        assert_eq!(
            resolve_context(&violation, &d, Some("hi")),
            ViolationContext::default()
        );
    }

    #[test]
    fn node_at_path_resolves_nested_and_rejects_off_tree() {
        let d = doc(vec![AdfNode::paragraph(vec![AdfNode::text("hi")])]);
        assert_eq!(node_at_path(&d, &[0]).unwrap().node_type, "paragraph");
        assert_eq!(
            node_at_path(&d, &[0, 0]).unwrap().text.as_deref(),
            Some("hi")
        );
        assert!(node_at_path(&d, &[5]).is_none());
        assert!(node_at_path(&d, &[0, 9]).is_none());
    }

    #[test]
    fn truncate_excerpt_shortens_long_runs() {
        assert_eq!(truncate_excerpt("abc"), "abc");
        let long = "x".repeat(EXCERPT_MAX_CHARS + 5);
        let t = truncate_excerpt(&long);
        assert!(t.ends_with('…'), "got: {t}");
        assert_eq!(t.chars().count(), EXCERPT_MAX_CHARS + 1);
    }

    #[test]
    fn try_new_error_names_offending_text_without_source() {
        // A strong+code text node. `try_new` has no JFM source, so the message
        // carries the offending run's text but no line:column.
        let text = AdfNode {
            node_type: "text".to_string(),
            attrs: None,
            content: None,
            text: Some("/api/v1/example".to_string()),
            marks: Some(vec![
                crate::atlassian::adf::AdfMark::strong(),
                crate::atlassian::adf::AdfMark::code(),
            ]),
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let d = doc(vec![AdfNode::paragraph(vec![text])]);
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("in text: \"/api/v1/example\""), "got: {msg}");
        assert!(
            !msg.contains("at line"),
            "no source ⇒ no line:col, got: {msg}"
        );
    }

    #[test]
    fn markdown_to_validated_adf_reports_line_column_and_excerpt() {
        // Issue #1087: an inline-code run carrying an illegal companion mark
        // is rejected by the validator with the source location. Bold+code no
        // longer reaches the validator (the converter splits it, issue #1391),
        // so an explicit span-syntax `underline` keeps this path covered. The
        // offending run sits on line 5 of the source.
        let src =
            "# Heading\n\nIntro paragraph.\n\nHere is [`/api/v1/example`]{underline} in a sentence.\n";
        let err = markdown_to_validated_adf(src).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/api/v1/example"), "excerpt, got: {msg}");
        assert!(msg.contains("at line 5"), "line, got: {msg}");
        assert!(msg.contains("column"), "column, got: {msg}");
    }

    #[test]
    fn markdown_to_validated_adf_accepts_clean_document() {
        let v = markdown_to_validated_adf("# Title\n\nA clean paragraph.\n").unwrap();
        assert!(!v.content.is_empty());
    }

    #[test]
    fn markdown_to_validated_adf_accepts_emphasis_around_inline_code() {
        // Issue #1391: bold/italic/strike wrapping inline code used to abort
        // the whole write here; the converter now splits the marks into legal
        // adjacent runs, so validation succeeds end-to-end.
        for src in [
            "Here is **`/api/v1/example`** in a sentence.\n",
            "*`x`* and ~~`y`~~\n",
            "**foo `bar` baz** with **[`x`](https://e.com)**\n",
        ] {
            let v = markdown_to_validated_adf(src)
                .unwrap_or_else(|e| panic!("expected {src:?} to validate, got: {e}"));
            assert!(!v.content.is_empty());
        }
    }

    /// The ADF Confluence returns for a task list written in storage format
    /// without task ids, as a document.
    fn stored_task_list() -> AdfDocument {
        AdfDocument::from_json_str(
            r#"{"version":1,"type":"doc","content":[
                {"type":"taskList","attrs":{"localId":""},"content":[
                    {"type":"taskItem","attrs":{"state":"TODO","localId":null},
                     "content":[{"type":"text","text":"one"}]},
                    {"type":"taskItem","attrs":{"state":"DONE","localId":null},
                     "content":[{"type":"text","text":"two"}]}]}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn try_new_accepts_task_items_confluence_stores_without_an_id() {
        // Issue rust-works/jiraiya#312: the validator refused these, so the
        // page could not be written back as ADF.
        let v = ValidatedAdfDocument::try_new(stored_task_list()).unwrap();
        let json = serde_json::to_value(&v).unwrap();
        let items = json["content"][0]["content"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        for item in items {
            assert_eq!(item["attrs"]["localId"], "", "{item}");
        }
        assert_eq!(items[1]["attrs"]["state"], "DONE");
    }

    #[test]
    fn try_new_fills_a_missing_local_id_at_any_depth() {
        let d = AdfDocument::from_json_str(
            r#"{"version":1,"type":"doc","content":[
                {"type":"decisionList","content":[
                    {"type":"decisionItem","attrs":{"state":"DECIDED"},
                     "content":[{"type":"text","text":"d"}]}]},
                {"type":"bulletList","content":[{"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"p"}]},
                    {"type":"taskList","attrs":null,"content":[
                        {"type":"taskItem","attrs":{"state":"TODO","localId":"kept"},
                         "content":[{"type":"text","text":"t"}]}]}]}]}]}"#,
        )
        .unwrap();
        let json = serde_json::to_value(ValidatedAdfDocument::try_new(d).unwrap()).unwrap();
        let decisions = &json["content"][0];
        assert_eq!(decisions["attrs"], serde_json::json!({"localId": ""}));
        assert_eq!(
            decisions["content"][0]["attrs"],
            serde_json::json!({"state": "DECIDED", "localId": ""})
        );
        let item = &json["content"][1]["content"][0];
        assert!(
            item.get("attrs").is_none(),
            "a listItem is left alone: {item}"
        );
        assert!(item["content"][0].get("attrs").is_none());
        let tasks = &item["content"][1];
        assert_eq!(tasks["attrs"], serde_json::json!({"localId": ""}));
        assert_eq!(tasks["content"][0]["attrs"]["localId"], "kept");
    }

    #[test]
    fn try_new_still_refuses_a_task_item_without_a_state() {
        let d = AdfDocument::from_json_str(
            r#"{"version":1,"type":"doc","content":[{"type":"taskList","content":[
                {"type":"taskItem","content":[{"type":"text","text":"t"}]}]}]}"#,
        )
        .unwrap();
        let err = ValidatedAdfDocument::try_new(d).unwrap_err();
        assert!(
            matches!(err.violations.as_slice(), [AdfSchemaViolation::MissingAttr { attr_name, .. }]
                if attr_name == "state"),
            "{:?}",
            err.violations
        );
    }

    #[test]
    fn fill_missing_local_ids_leaves_attrs_that_are_not_an_object() {
        let mut nodes: Vec<AdfNode> = serde_json::from_value(serde_json::json!([
            {"type": "taskList", "attrs": ["odd"]}
        ]))
        .unwrap();
        fill_missing_local_ids_in(&mut nodes);
        assert_eq!(nodes[0].attrs, Some(serde_json::json!(["odd"])));
    }

    #[test]
    fn try_new_refuses_an_attachment_image_the_content_does_not_hold() {
        // Issue rust-works/jiraiya#915.
        let image = markdown_to_adf("![a](attachment:a.png)\n").unwrap();
        let err = ValidatedAdfDocument::try_new(image.clone()).unwrap_err();
        assert!(err.violations.is_empty());
        let message = err.to_string();
        assert!(
            message.starts_with("Refused to send `attachment:a.png`"),
            "{message}"
        );
        let stored = AttachmentRefs::of_doc(&image);
        ValidatedAdfDocument::try_new_over(image, None, &stored).unwrap();

        // Both are reported when the document is invalid too.
        let both =
            markdown_to_adf(":::panel{type=info}\n:::expand\n![a](attachment:a.png)\n:::\n:::\n")
                .unwrap();
        let message = ValidatedAdfDocument::try_new(both).unwrap_err().to_string();
        assert!(message.contains("cannot be a child of"), "{message}");
        assert!(message.contains("`attachment:a.png`"), "{message}");
    }

    // ── documents inside field values (rust-works/jiraiya#914) ──

    /// The refusal of `value` over `held`.
    fn refusal(value: &serde_json::Value, held: &[serde_json::Value]) -> String {
        format!("{:#}", check_value_schema(value, held).unwrap_err())
    }

    #[test]
    fn a_document_anywhere_in_a_value_is_checked() {
        let invalid = crate::test_support::expand_in_panel_body("a");
        for value in [
            serde_json::json!("{type: doc}"),
            serde_json::Value::Null,
            serde_json::json!({"type": "option", "value": "a"}),
            crate::test_support::paragraph_body("a"),
            // A task without a `localId` is given one before it is checked.
            serde_json::json!({"version": 1, "type": "doc", "content": [
                {"type": "taskList", "content": [{"type": "taskItem", "attrs": {"state": "TODO"}}]}
            ]}),
        ] {
            check_value_schema(&value, &[]).unwrap();
        }
        for value in [invalid.clone(), serde_json::json!([{"a": invalid}])] {
            let message = refusal(&value, &[]);
            assert!(
                message.starts_with("invalid ADF nesting — `expand` cannot be a child of `panel`"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_value_that_is_not_adf_is_refused_unless_held() {
        for value in [
            serde_json::json!({"type": "doc"}),
            serde_json::json!({"type": "doc", "version": 1, "content": [{"text": "a"}]}),
        ] {
            let message = refusal(&value, &[]);
            assert!(
                message.starts_with("Not a valid ADF document: "),
                "{message}"
            );
            check_value_schema(&value, std::slice::from_ref(&value)).unwrap();
        }
    }

    #[test]
    fn the_field_of_an_entry_is_named() {
        let edits = serde_json::json!({"richTextFields": [{
            "fieldId": "environment",
            "richText": {"adfValue": crate::test_support::expand_in_panel_body("a")}
        }]});
        let message = refusal(&edits, &[]);
        assert!(
            message.starts_with("The field `environment` cannot be sent: invalid ADF nesting"),
            "{message}"
        );
    }

    #[test]
    fn a_held_document_may_be_edited_but_not_broken_further() {
        let held = [crate::test_support::expand_in_panel_body("a")];
        check_value_schema(&held[0], &held).unwrap();
        // An edit before the break moves it.
        let mut edited = crate::test_support::expand_in_panel_body("changed");
        let first = edited["content"][0].clone();
        edited["content"].as_array_mut().unwrap().insert(0, first);
        check_value_schema(&edited, &held).unwrap();

        let mut twice = held[0].clone();
        let panel = twice["content"][1].clone();
        twice["content"].as_array_mut().unwrap().push(panel);
        let message = refusal(&twice, &held);
        // Only the one the held document does not have.
        assert_eq!(message.matches("cannot be a child").count(), 1, "{message}");

        let mut other = held[0].clone();
        other["content"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "bulletList", "content": []}));
        let message = refusal(&other, &held);
        assert!(message.contains("bulletList"), "{message}");
        assert!(!message.contains("cannot be a child"), "{message}");

        assert!(check_value_schema(&held[0], &[serde_json::Value::Null]).is_err());
    }

    #[test]
    fn a_held_break_of_any_kind_is_known_again_where_it_moves() {
        let text = |marks: serde_json::Value| serde_json::json!({"type": "text", "text": "a", "marks": marks});
        let paragraph = |content: serde_json::Value| serde_json::json!({"type": "paragraph", "content": [content]});
        let doc = |blocks: &[serde_json::Value]| serde_json::json!({"version": 1, "type": "doc", "content": blocks});
        let held: Vec<serde_json::Value> = [
            paragraph(serde_json::json!({"type": "text"})),
            serde_json::json!({"type": "panel", "content": [paragraph(text(serde_json::json!([])))]}),
            serde_json::json!({"type": "heading", "attrs": {"level": 9}}),
            paragraph(text(serde_json::json!([{"type": "border", "attrs": {"size": 1, "color": "#000000"}}]))),
            paragraph(text(serde_json::json!([{"type": "link", "attrs": {}}]))),
            paragraph(text(serde_json::json!([{"type": "code"}, {"type": "strong"}]))),
            paragraph(text(serde_json::json!([
                {"type": "textColor", "attrs": {"color": "#000000"}},
                {"type": "textColor", "attrs": {"color": "#ffffff"}}
            ]))),
        ]
        .to_vec();
        for block in held {
            let held = [doc(std::slice::from_ref(&block))];
            assert!(check_value_schema(&held[0], &[]).is_err(), "{block}");
            let moved = doc(&[paragraph(text(serde_json::json!([]))), block]);
            check_value_schema(&moved, &held).unwrap_or_else(|err| panic!("{err:#}"));
        }
    }

    #[test]
    fn a_held_bad_mark_is_known_again_after_an_inline_sibling_is_added() {
        let text = |marks: serde_json::Value| serde_json::json!({"type": "text", "text": "marked", "marks": marks});
        let doc = |inline: &[serde_json::Value]| {
            serde_json::json!({"version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": inline}
            ]})
        };
        let before = serde_json::json!({"type": "text", "text": "before "});
        // Each is reported with the position of its node in the paragraph.
        let refused_anew: Vec<serde_json::Value> = [
            serde_json::json!([{"type": "border", "attrs": {"size": 1, "color": "#000000"}}]),
            serde_json::json!([{"type": "code"}, {"type": "strong"}]),
            serde_json::json!([
                {"type": "textColor", "attrs": {"color": "#000000"}},
                {"type": "textColor", "attrs": {"color": "#ffffff"}}
            ]),
        ]
        .into_iter()
        .filter(|marks| {
            let held = [doc(&[text(marks.clone())])];
            assert!(check_value_schema(&held[0], &[]).is_err(), "{marks}");
            let edited = doc(&[before.clone(), text(marks.clone())]);
            check_value_schema(&edited, &held).is_err()
        })
        .collect();
        assert!(refused_anew.is_empty(), "{refused_anew:?}");

        // A bad attribute is reported with the position of its mark instead.
        let link = serde_json::json!({"type": "link", "attrs": {}});
        let held = [doc(&[text(serde_json::json!([link]))])];
        let edited = doc(&[text(serde_json::json!([{"type": "strong"}, link]))]);
        check_value_schema(&edited, &held).unwrap();
    }

    // ── `localId`s in field values (rust-works/jiraiya#939) ──

    #[test]
    fn a_value_is_given_the_local_ids_a_body_is() {
        let document = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "taskList", "content": [
                {"type": "taskItem", "attrs": null},
                {"type": "taskItem", "attrs": {"localId": null, "state": "TODO"}},
                {"type": "taskItem", "attrs": {"localId": "kept", "state": "DONE"}},
                {"type": "taskList", "attrs": {}, "content": [
                    {"type": "taskItem", "attrs": {"state": "TODO"}}
                ]}
            ]},
            {"type": "panel", "content": [
                {"type": "decisionList", "content": [{"type": "decisionItem"}]}
            ]},
            {"type": "paragraph", "content": [{"type": "text", "text": "a"}]}
        ]});
        let mut as_a_body: AdfDocument = serde_json::from_value(document.clone()).unwrap();
        fill_missing_local_ids(&mut as_a_body);

        let mut value = serde_json::json!({"a": [document], "b": document});
        fill_value_local_ids(&mut value);

        for filled in [&value["a"][0], &value["b"]] {
            let parsed: AdfDocument = serde_json::from_value(filled.clone()).unwrap();
            assert_eq!(parsed, as_a_body);
        }
    }

    #[test]
    fn filling_a_value_changes_nothing_else() {
        // What a parsed document would not keep, attributes that are not an
        // object, a document without content and nodes outside a document.
        let mut value = serde_json::json!({
            "extra": {"type": "taskItem"},
            "empty": {"type": "doc"},
            "document": {"version": 1, "type": "doc", "extra": true, "content": [
                {"type": "taskItem", "attrs": "not an object", "extra": true},
                {"type": "paragraph", "extra": true},
                "not a node"
            ]}
        });
        let given = value.clone();
        fill_value_local_ids(&mut value);
        assert_eq!(value, given);
    }
}
