//! Confluence page templates: wire and output types, the body formats a
//! template is read in, and the filling of its variables.
//!
//! Confluence REST API v2 has no template API, so the requests use v1
//! (`/wiki/rest/api/template/...`). They are made by
//! [`ConfluenceApi`](crate::atlassian::confluence_api::ConfluenceApi)
//! (`list_templates`, `get_template`, `template_page`,
//! `create_from_template`).
//!
//! On Cloud a template's body can be read as ADF whatever format it was saved
//! in. A template variable (`<at:var>` in storage format) is an
//! `inlineExtension` there, of type [`TEMPLATE_EXTENSION_TYPE`] and key
//! [`VARIABLE_EXTENSION_KEY`], naming the variable in `parameters.name`.
//! Confluence keeps one created on a page as it is, and shows nothing in its
//! place, so [`fill_variables`] replaces each with its value or, when it has
//! none, with its name in braces.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_validated::{markdown_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::convert::adf_to_markdown;
use crate::atlassian::document::strip_bom;

/// The `extensionType` of the ADF node that stands for a template variable.
pub const TEMPLATE_EXTENSION_TYPE: &str = "com.atlassian.confluence.template";

/// The `extensionKey` of the ADF node that stands for a template variable.
pub const VARIABLE_EXTENSION_KEY: &str = "variable";

/// Which templates a listing lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TemplateKind {
    /// Content templates, made by users of the site.
    #[default]
    Content,
    /// Blueprint templates, which come with Confluence and its apps.
    Blueprint,
}

impl TemplateKind {
    /// The v1 path of the listing, under `rest/api`.
    pub(crate) const fn listing_path(self) -> &'static str {
        match self {
            Self::Content => "template/page",
            Self::Blueprint => "template/blueprint",
        }
    }

    /// What the listing lists, for error messages.
    pub(crate) const fn noun(self) -> &'static str {
        match self {
            Self::Content => "Confluence content templates",
            Self::Blueprint => "Confluence blueprint templates",
        }
    }
}

/// The form a template's body is read in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum TemplateFormat {
    /// JFM markdown: the body alone, with no frontmatter.
    #[default]
    Jfm,
    /// ADF JSON.
    Adf,
    /// Confluence storage format (XHTML), as Confluence keeps it.
    Storage,
}

impl TemplateFormat {
    /// Parses `jfm`, `adf` or `storage`, ignoring case and surrounding space.
    pub fn parse(raw: &str) -> Result<Self> {
        [Self::Jfm, Self::Adf, Self::Storage]
            .into_iter()
            .find(|f| f.as_str().eq_ignore_ascii_case(raw.trim()))
            .with_context(|| {
                format!(
                    "Invalid template format \"{raw}\"; expected \"jfm\", \"adf\" or \"storage\""
                )
            })
    }

    /// The name of the format.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jfm => "jfm",
            Self::Adf => "adf",
            Self::Storage => "storage",
        }
    }

    /// The body representation Confluence is asked for: ADF for JFM too.
    pub const fn representation(self) -> TemplateBody {
        match self {
            Self::Jfm | Self::Adf => TemplateBody::Adf,
            Self::Storage => TemplateBody::Storage,
        }
    }
}

/// A representation of a template's body that Confluence serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateBody {
    /// ADF (`atlas_doc_format`), as a JSON string.
    Adf,
    /// Storage format.
    Storage,
}

impl TemplateBody {
    /// The name Confluence gives the representation, as in `expand=body.{it}`.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Adf => "atlas_doc_format",
            Self::Storage => "storage",
        }
    }
}

/// A template body ready to send to Confluence (`POST` or `PUT`
/// `/wiki/rest/api/template`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateBodyInput {
    /// The representation Confluence will receive (`atlas_doc_format` or
    /// `storage`).
    pub representation: TemplateBody,
    /// The body value: a validated ADF JSON string or Confluence storage
    /// XHTML.
    pub value: String,
}

impl TemplateBodyInput {
    /// Parses a template body from `raw` in `format`.
    ///
    /// JFM is body-only markdown (no frontmatter, symmetric with
    /// [`render_template`]), converted to validated ADF. ADF is parsed and
    /// validated against the ADF schema. Storage format is kept as given.
    ///
    /// # Errors
    ///
    /// Fails when JFM cannot be converted to valid ADF, or when ADF input is
    /// not valid ADF JSON.
    pub fn parse(format: TemplateFormat, raw: &str) -> Result<Self> {
        match format {
            TemplateFormat::Jfm => {
                let adf = markdown_to_validated_adf(strip_bom(raw))
                    .context("Failed to convert the template's JFM body to ADF")?;
                let value =
                    serde_json::to_string(&*adf).context("Failed to serialize the template ADF")?;
                Ok(Self {
                    representation: TemplateBody::Adf,
                    value,
                })
            }
            TemplateFormat::Adf => {
                let doc = AdfDocument::from_json_str(raw)
                    .context("Failed to parse the template's ADF body")?;
                let adf = ValidatedAdfDocument::try_new(doc)
                    .context("The template's body is not valid ADF")?;
                let value =
                    serde_json::to_string(&*adf).context("Failed to serialize the template ADF")?;
                Ok(Self {
                    representation: TemplateBody::Adf,
                    value,
                })
            }
            TemplateFormat::Storage => Ok(Self {
                representation: TemplateBody::Storage,
                value: raw.to_string(),
            }),
        }
    }

    /// Wraps raw Confluence storage XHTML directly, used when preserving an
    /// existing template's body during a metadata-only update.
    pub(crate) fn storage(value: String) -> Self {
        Self {
            representation: TemplateBody::Storage,
            value,
        }
    }

    /// Serializes this body as the `ContentTemplateBodyCreate` JSON object
    /// expected by `POST`/`PUT /wiki/rest/api/template`.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let key = self.representation.as_str();
        serde_json::json!({
            key: {
                "value": self.value,
                "representation": key,
            }
        })
    }
}

/// A template as `GET /wiki/rest/api/template/...` returns it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TemplateEntry {
    template_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    template_type: Option<String>,
    #[serde(default)]
    space: Option<TemplateSpace>,
    #[serde(default)]
    labels: Vec<TemplateLabel>,
    #[serde(default)]
    pub(crate) body: Option<TemplateBodyEntry>,
}

/// The space of a space template.
#[derive(Deserialize)]
struct TemplateSpace {
    key: String,
}

/// A label of a template.
#[derive(Deserialize)]
struct TemplateLabel {
    name: String,
    #[serde(default)]
    prefix: Option<String>,
}

impl TemplateLabel {
    /// The label as [`ConfluenceTemplate::labels`] lists it: a global label
    /// by its name, any other as `prefix:name`.
    fn listed(self) -> String {
        match self.prefix {
            Some(prefix) if prefix != "global" => format!("{prefix}:{}", self.name),
            _ => self.name,
        }
    }
}

/// The `body` of a template, in the representations that were expanded.
#[derive(Deserialize)]
pub(crate) struct TemplateBodyEntry {
    #[serde(default)]
    storage: Option<TemplateBodyValue>,
    #[serde(default)]
    atlas_doc_format: Option<TemplateBodyValue>,
}

impl TemplateBodyEntry {
    /// The body in `representation`, if Confluence sent it.
    pub(crate) fn value(self, representation: TemplateBody) -> Option<String> {
        match representation {
            TemplateBody::Adf => self.atlas_doc_format,
            TemplateBody::Storage => self.storage,
        }
        .map(|body| body.value)
    }
}

/// One representation of a template's body.
#[derive(Deserialize)]
struct TemplateBodyValue {
    value: String,
}

/// A Confluence page template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceTemplate {
    /// The template's ID: a number for a content template, a UUID for a
    /// blueprint template.
    pub id: String,
    /// The template's name.
    pub name: String,
    /// The template's description, empty when it has none.
    pub description: String,
    /// `page` for a content template, `blueprint` for a blueprint template.
    pub template_type: String,
    /// The key of the space the template belongs to, absent for a global
    /// template.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// The template's labels: a global label by its name, any other (such as
    /// a personal `my` label) as `prefix:name`. A page created from the
    /// template is given the global ones. No label name holds a `:`.
    pub labels: Vec<String>,
}

impl From<TemplateEntry> for ConfluenceTemplate {
    fn from(entry: TemplateEntry) -> Self {
        Self {
            id: entry.template_id,
            name: entry.name,
            description: entry.description.unwrap_or_default(),
            template_type: entry.template_type.unwrap_or_default(),
            space_key: entry.space.map(|space| space.key),
            labels: entry
                .labels
                .into_iter()
                .map(TemplateLabel::listed)
                .collect(),
        }
    }
}

/// One page of a template listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceTemplatePage {
    /// The templates on this page.
    pub results: Vec<ConfluenceTemplate>,
    /// The cursor of the next page (an offset), when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A template's body with its variables filled.
#[derive(Debug)]
pub struct FilledTemplate {
    /// The body.
    pub doc: AdfDocument,
    /// The variables that were given no value, in the order they first
    /// appear. Each shows as its name in braces.
    pub unfilled: Vec<String>,
}

/// Renders a template's `body` in `format`.
///
/// `body` is in `format`'s representation (see
/// [`TemplateFormat::representation`]). JFM is the body alone, with no
/// frontmatter; ADF is pretty-printed; storage format is returned as it is.
///
/// # Errors
///
/// Fails when an ADF body is not ADF.
pub fn render_template(format: TemplateFormat, body: &str) -> Result<String> {
    match format {
        TemplateFormat::Storage => Ok(body.to_string()),
        TemplateFormat::Adf => {
            let value: serde_json::Value =
                serde_json::from_str(body).context("Failed to parse the template's ADF body")?;
            serde_json::to_string_pretty(&value).context("Failed to serialize ADF JSON")
        }
        TemplateFormat::Jfm => {
            let doc = AdfDocument::from_json_str(body)
                .context("Failed to parse the template's ADF body")?;
            adf_to_markdown(&doc)
        }
    }
}

/// Parses `NAME=VALUE` pairs into the values of template variables, as
/// [`variable_values`] reads them.
///
/// # Errors
///
/// Fails on a pair with no `=`, and as [`variable_values`] does.
pub fn parse_variables(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let pairs = pairs
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .with_context(|| {
                    format!("Invalid template variable \"{pair}\"; expected NAME=VALUE")
                })
        })
        .collect::<Result<Vec<_>>>()?;
    variable_values(pairs)
}

/// The values of template variables, by name. Each name is trimmed; each
/// value is kept as given, and may be empty.
///
/// # Errors
///
/// Fails on an empty name, and on a name given twice.
pub fn variable_values(
    pairs: impl IntoIterator<Item = (String, String)>,
) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for (name, value) in pairs {
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("A template variable's name is empty");
        }
        if values.insert(name.to_string(), value).is_some() {
            anyhow::bail!("Template variable \"{name}\" is given more than once");
        }
    }
    Ok(values)
}

/// The name of the template variable `node` stands for, or `None` when it
/// stands for none.
fn variable_name(node: &AdfNode) -> Option<&str> {
    if node.node_type != "inlineExtension" {
        return None;
    }
    let attrs = node.attrs.as_ref()?;
    if attrs.get("extensionType")?.as_str()? != TEMPLATE_EXTENSION_TYPE
        || attrs.get("extensionKey")?.as_str()? != VARIABLE_EXTENSION_KEY
    {
        return None;
    }
    attrs.get("parameters")?.get("name")?.as_str()
}

/// The names of the variables in `nodes`, in the order they first appear.
fn collect_variables(nodes: &[AdfNode], names: &mut Vec<String>) {
    for node in nodes {
        if let Some(name) = variable_name(node) {
            if !names.iter().any(|known| known == name) {
                names.push(name.to_string());
            }
        }
        if let Some(content) = &node.content {
            collect_variables(content, names);
        }
    }
}

/// The names of the template variables in `doc`, in the order they first
/// appear.
pub fn template_variables(doc: &AdfDocument) -> Vec<String> {
    let mut names = Vec::new();
    collect_variables(&doc.content, &mut names);
    names
}

/// The inline nodes that show `value`: its lines as text, with a hard break
/// between each two.
fn value_nodes(value: &str) -> Vec<AdfNode> {
    let mut nodes = Vec::new();
    for (index, line) in value.split('\n').enumerate() {
        if index > 0 {
            nodes.push(AdfNode::hard_break());
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !line.is_empty() {
            nodes.push(AdfNode::text(line));
        }
    }
    nodes
}

/// Replaces the variables in `nodes`: each named in `values` with its value,
/// any other with its name in braces, which it adds to `unfilled`.
fn replace_variables(
    nodes: Vec<AdfNode>,
    values: &BTreeMap<String, String>,
    unfilled: &mut Vec<String>,
) -> Vec<AdfNode> {
    let mut replaced = Vec::with_capacity(nodes.len());
    for mut node in nodes {
        if let Some(name) = variable_name(&node) {
            if let Some(value) = values.get(name) {
                replaced.extend(value_nodes(value));
            } else {
                if !unfilled.iter().any(|known| known == name) {
                    unfilled.push(name.to_string());
                }
                replaced.push(AdfNode::text(&format!("{{{name}}}")));
            }
            continue;
        }
        if let Some(content) = node.content.take() {
            node.content = Some(replace_variables(content, values, unfilled));
        }
        replaced.push(node);
    }
    replaced
}

/// Fills the template variables of `doc` with `values`, as text. A variable
/// with no value is replaced by its name in braces (`{name}`) and listed in
/// [`FilledTemplate::unfilled`].
///
/// # Errors
///
/// Fails, naming the template's variables, when `values` names a variable
/// `doc` does not have.
pub fn fill_variables(
    doc: AdfDocument,
    values: &BTreeMap<String, String>,
) -> Result<FilledTemplate> {
    let names = template_variables(&doc);
    let unknown: Vec<&str> = values
        .keys()
        .filter(|name| !names.contains(name))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        let has = if names.is_empty() {
            "the template has no variables".to_string()
        } else {
            format!("its variables are {}", names.join(", "))
        };
        anyhow::bail!(
            "The template has no variable named {}: {has}",
            unknown.join(", ")
        );
    }
    let mut unfilled = Vec::new();
    let content = replace_variables(doc.content, values, &mut unfilled);
    Ok(FilledTemplate {
        doc: AdfDocument { content, ..doc },
        unfilled,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn variable(name: &str) -> serde_json::Value {
        json!({
            "type": "inlineExtension",
            "attrs": {
                "extensionType": TEMPLATE_EXTENSION_TYPE,
                "extensionKey": VARIABLE_EXTENSION_KEY,
                "parameters": {"name": name, "type": "text"}
            }
        })
    }

    fn doc(content: serde_json::Value) -> AdfDocument {
        serde_json::from_value(json!({"version": 1, "type": "doc", "content": content})).unwrap()
    }

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn json_of(doc: &AdfDocument) -> serde_json::Value {
        serde_json::to_value(doc).unwrap()
    }

    #[test]
    fn template_format_parses_and_names_each_format() {
        for format in [
            TemplateFormat::Jfm,
            TemplateFormat::Adf,
            TemplateFormat::Storage,
        ] {
            assert_eq!(TemplateFormat::parse(format.as_str()).unwrap(), format);
        }
        assert_eq!(TemplateFormat::parse(" ADF ").unwrap(), TemplateFormat::Adf);
        assert_eq!(
            TemplateFormat::parse("xml").unwrap_err().to_string(),
            "Invalid template format \"xml\"; expected \"jfm\", \"adf\" or \"storage\""
        );
        assert_eq!(TemplateFormat::Jfm.representation(), TemplateBody::Adf);
        assert_eq!(TemplateFormat::Adf.representation(), TemplateBody::Adf);
        assert_eq!(
            TemplateFormat::Storage.representation(),
            TemplateBody::Storage
        );
        assert_eq!(TemplateBody::Adf.as_str(), "atlas_doc_format");
        assert_eq!(TemplateBody::Storage.as_str(), "storage");
    }

    #[test]
    fn template_kind_names_its_listing() {
        assert_eq!(TemplateKind::default(), TemplateKind::Content);
        assert_eq!(TemplateKind::Content.listing_path(), "template/page");
        assert_eq!(TemplateKind::Blueprint.listing_path(), "template/blueprint");
        assert_eq!(TemplateKind::Content.noun(), "Confluence content templates");
        assert_eq!(
            TemplateKind::Blueprint.noun(),
            "Confluence blueprint templates"
        );
    }

    #[test]
    fn a_template_entry_becomes_a_template() {
        let entry: TemplateEntry = serde_json::from_value(json!({
            "templateId": "123",
            "name": "Meeting notes",
            "description": "Notes",
            "templateType": "page",
            "space": {"key": "ENG", "id": 1},
            "labels": [
                {"prefix": "global", "name": "meeting", "id": "9"},
                {"prefix": "my", "name": "todo"},
                {"name": "bare"}
            ]
        }))
        .unwrap();
        assert_eq!(
            ConfluenceTemplate::from(entry),
            ConfluenceTemplate {
                id: "123".to_string(),
                name: "Meeting notes".to_string(),
                description: "Notes".to_string(),
                template_type: "page".to_string(),
                space_key: Some("ENG".to_string()),
                labels: vec![
                    "meeting".to_string(),
                    "my:todo".to_string(),
                    "bare".to_string()
                ],
            }
        );
        // A global template has no space, and may have no description.
        let entry: TemplateEntry =
            serde_json::from_value(json!({"templateId": "u-u-i-d"})).unwrap();
        let template = ConfluenceTemplate::from(entry);
        assert_eq!(template.space_key, None);
        assert_eq!(template.description, "");
        assert!(template.labels.is_empty());
        let yaml = crate::data::yaml::to_yaml(&template).unwrap();
        assert!(!yaml.contains("space_key"), "{yaml}");
    }

    #[test]
    fn a_body_entry_gives_the_representation_asked_for() {
        let body: TemplateBodyEntry = serde_json::from_value(json!({
            "storage": {"value": "<p>x</p>", "representation": "storage"}
        }))
        .unwrap();
        assert_eq!(
            body.value(TemplateBody::Storage).as_deref(),
            Some("<p>x</p>")
        );
        let body: TemplateBodyEntry = serde_json::from_value(json!({
            "storage": {"value": "<p>x</p>"}
        }))
        .unwrap();
        assert_eq!(body.value(TemplateBody::Adf), None);
    }

    #[test]
    fn render_template_renders_each_format() {
        let body = json!({"version": 1, "type": "doc", "content": [
            {"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": "Agenda"}]},
            {"type": "paragraph", "content": [variable("who")]}
        ]})
        .to_string();
        assert_eq!(
            render_template(TemplateFormat::Jfm, &body).unwrap(),
            "## Agenda\n\n:extension[]{type=com.atlassian.confluence.template key=variable \
             params='{\"name\":\"who\",\"type\":\"text\"}'}\n"
        );
        let adf = render_template(TemplateFormat::Adf, &body).unwrap();
        assert!(adf.starts_with("{\n  \""), "{adf}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&adf).unwrap(),
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        );
        assert_eq!(
            render_template(TemplateFormat::Storage, "<p>x</p>").unwrap(),
            "<p>x</p>"
        );
        for format in [TemplateFormat::Jfm, TemplateFormat::Adf] {
            assert_eq!(
                render_template(format, "nope").unwrap_err().to_string(),
                "Failed to parse the template's ADF body"
            );
        }
    }

    #[test]
    fn parse_variables_reads_name_value_pairs() {
        let pairs = [
            "who=Ann".to_string(),
            " when = 1=2 ".to_string(),
            "empty=".to_string(),
        ];
        assert_eq!(
            parse_variables(&pairs).unwrap(),
            values(&[("who", "Ann"), ("when", " 1=2 "), ("empty", "")])
        );
        assert!(parse_variables(&[]).unwrap().is_empty());
    }

    #[test]
    fn parse_variables_refuses_bad_pairs() {
        let err = |pair: &[&str]| {
            let pairs: Vec<String> = pair.iter().map(|p| (*p).to_string()).collect();
            parse_variables(&pairs).unwrap_err().to_string()
        };
        assert_eq!(
            err(&["who"]),
            "Invalid template variable \"who\"; expected NAME=VALUE"
        );
        assert_eq!(err(&[" =x"]), "A template variable's name is empty");
        assert_eq!(
            err(&["who=a", " who =b"]),
            "Template variable \"who\" is given more than once"
        );
    }

    #[test]
    fn template_variables_lists_each_name_once_in_order() {
        let doc = doc(json!([
            {"type": "paragraph", "content": [variable("who"), {"type": "text", "text": " "}, variable("when")]},
            {"type": "table", "content": [{"type": "tableRow", "content": [{"type": "tableCell", "content": [
                {"type": "paragraph", "content": [variable("who")]}
            ]}]}]}
        ]));
        assert_eq!(template_variables(&doc), ["who", "when"]);
    }

    #[test]
    fn other_extensions_are_not_variables() {
        let doc = doc(json!([{"type": "paragraph", "content": [
            {"type": "inlineExtension", "attrs": {"extensionType": "com.atlassian.confluence.macro.core", "extensionKey": "anchor", "parameters": {"name": "x"}}},
            {"type": "inlineExtension", "attrs": {"extensionType": TEMPLATE_EXTENSION_TYPE, "extensionKey": "other", "parameters": {"name": "y"}}},
            {"type": "inlineExtension", "attrs": {"extensionType": TEMPLATE_EXTENSION_TYPE, "extensionKey": VARIABLE_EXTENSION_KEY}},
            {"type": "inlineExtension"},
            {"type": "text", "text": "name"}
        ]}]));
        assert!(template_variables(&doc).is_empty());
        let filled = fill_variables(doc.clone(), &BTreeMap::new()).unwrap();
        assert_eq!(json_of(&filled.doc), json_of(&doc));
        assert!(filled.unfilled.is_empty());
    }

    #[test]
    fn fill_variables_fills_given_values_and_marks_the_rest() {
        let doc = doc(json!([
            {"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": "By "}, variable("who")]},
            {"type": "paragraph", "content": [variable("notes"), variable("missing"), variable("missing")]},
            {"type": "paragraph", "content": [variable("blank")]}
        ]));
        let filled = fill_variables(
            doc,
            &values(&[("who", "Ann"), ("notes", "one\r\ntwo\n"), ("blank", "")]),
        )
        .unwrap();
        assert_eq!(filled.unfilled, ["missing"]);
        assert_eq!(
            json_of(&filled.doc),
            json!({"version": 1, "type": "doc", "content": [
                {"type": "heading", "attrs": {"level": 2}, "content": [
                    {"type": "text", "text": "By "}, {"type": "text", "text": "Ann"}
                ]},
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "one"}, {"type": "hardBreak"},
                    {"type": "text", "text": "two"}, {"type": "hardBreak"},
                    {"type": "text", "text": "{missing}"}, {"type": "text", "text": "{missing}"}
                ]},
                {"type": "paragraph", "content": []}
            ]})
        );
    }

    #[test]
    fn fill_variables_refuses_a_value_for_no_variable() {
        let with =
            doc(json!([{"type": "paragraph", "content": [variable("who"), variable("when")]}]));
        assert_eq!(
            fill_variables(with, &values(&[("whom", "x"), ("who", "y")]))
                .unwrap_err()
                .to_string(),
            "The template has no variable named whom: its variables are who, when"
        );
        let without =
            doc(json!([{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]));
        assert_eq!(
            fill_variables(without, &values(&[("a", "1"), ("b", "2")]))
                .unwrap_err()
                .to_string(),
            "The template has no variable named a, b: the template has no variables"
        );
    }

    #[test]
    fn template_body_input_parses_each_format() {
        let jfm =
            TemplateBodyInput::parse(TemplateFormat::Jfm, "\u{feff}## Agenda\n\nNotes\n").unwrap();
        assert_eq!(jfm.representation, TemplateBody::Adf);
        let parsed: serde_json::Value = serde_json::from_str(&jfm.value).unwrap();
        assert_eq!(parsed["type"], "doc");
        assert_eq!(
            jfm.to_json()["atlas_doc_format"]["representation"],
            "atlas_doc_format"
        );

        let raw_adf = json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Hi"}]}
        ]})
        .to_string();
        let adf = TemplateBodyInput::parse(TemplateFormat::Adf, &raw_adf).unwrap();
        assert_eq!(adf.representation, TemplateBody::Adf);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&adf.value).unwrap(),
            serde_json::from_str::<serde_json::Value>(&raw_adf).unwrap()
        );

        let storage = TemplateBodyInput::parse(TemplateFormat::Storage, "<p>Hi</p>").unwrap();
        assert_eq!(storage.representation, TemplateBody::Storage);
        assert_eq!(storage.value, "<p>Hi</p>");
        assert_eq!(
            storage.to_json(),
            json!({"storage": {"value": "<p>Hi</p>", "representation": "storage"}})
        );
    }

    #[test]
    fn template_body_input_refuses_invalid_adf() {
        assert_eq!(
            TemplateBodyInput::parse(TemplateFormat::Adf, "not json")
                .unwrap_err()
                .to_string(),
            "Failed to parse the template's ADF body"
        );
        let invalid = json!({"version": 1, "type": "doc", "content": [
            {"type": "panel", "attrs": {"panelType": "info"}, "content": [
                {"type": "expand", "content": [{"type": "paragraph"}]}
            ]}
        ]})
        .to_string();
        assert_eq!(
            TemplateBodyInput::parse(TemplateFormat::Adf, &invalid)
                .unwrap_err()
                .to_string(),
            "The template's body is not valid ADF"
        );
    }
}
