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
//! [`VARIABLE_EXTENSION_KEY`], naming the variable in `parameters.name` and
//! its kind in `parameters.type` (`text` for an `<at:string>`).
//!
//! Only a *declared* variable reads that way. Storage format declares its
//! variables in an `<at:declarations>` element ahead of the body, which the
//! web editor writes; an `<at:var>` with no declaration is dropped from the
//! ADF, so a template written without one has no variables there
//! ([`undeclared_variables`]). A template written in storage format is
//! therefore given the declarations it lacks ([`declare_variables`]), and an
//! ADF variable node is given the `parameters.type` Confluence needs
//! ([`complete_variable_types`]): without it, Confluence answers a template
//! create or update with a `NullPointerException` (HTTP 400, or 500), as it
//! does for one with no `parameters.name`, which is refused.
//! Confluence keeps one created on a page as it is, and shows nothing in its
//! place, so [`fill_variables`] replaces each with its value or, when it has
//! none, with its name in braces.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};
use crate::atlassian::document::strip_bom;
use crate::atlassian::warnings;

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
    /// The body is then [prepared](Self::prepared).
    ///
    /// # Errors
    ///
    /// Fails when JFM cannot be converted to valid ADF, when ADF input is
    /// not valid ADF JSON, or as [`Self::prepared`] does.
    pub fn parse(format: TemplateFormat, raw: &str) -> Result<Self> {
        let body = match format {
            TemplateFormat::Jfm => {
                let source = strip_bom(raw);
                let doc = markdown_to_adf(source)
                    .context("Failed to convert the template's JFM body to ADF")?;
                // `attachment:` references are checked where the template is
                // created or updated.
                let refs = AttachmentRefs::of_doc(&doc);
                let adf = ValidatedAdfDocument::try_new_over(doc, Some(source), &refs)
                    .context("Failed to convert the template's JFM body to ADF")?;
                let value =
                    serde_json::to_string(&*adf).context("Failed to serialize the template ADF")?;
                Self {
                    representation: TemplateBody::Adf,
                    value,
                }
            }
            TemplateFormat::Adf => {
                let doc = AdfDocument::from_json_str(raw)
                    .context("Failed to parse the template's ADF body")?;
                let refs = AttachmentRefs::of_doc(&doc);
                let adf = ValidatedAdfDocument::try_new_over(doc, None, &refs)
                    .context("The template's body is not valid ADF")?;
                let value =
                    serde_json::to_string(&*adf).context("Failed to serialize the template ADF")?;
                Self {
                    representation: TemplateBody::Adf,
                    value,
                }
            }
            TemplateFormat::Storage => Self::storage(raw.to_string()),
        };
        body.prepared()
    }

    /// The `attachment:` images the body holds, which the template is sent
    /// with only where it holds them already.
    pub(crate) fn attachment_refs(&self) -> AttachmentRefs {
        match self.representation {
            TemplateBody::Storage => AttachmentRefs::of_storage(&self.value),
            TemplateBody::Adf => AttachmentRefs::of_json(&self.value),
        }
    }

    /// Wraps Confluence storage XHTML as it is, used when preserving an
    /// existing template's body during a metadata-only update.
    pub(crate) fn storage(value: String) -> Self {
        Self {
            representation: TemplateBody::Storage,
            value,
        }
    }

    /// Makes the body something Confluence keeps its variables from, which
    /// every request to create or update a template does before it sends
    /// the body ([`NewTemplate::new`](crate::atlassian::confluence_api::NewTemplate::new),
    /// `plan_template_update`), whoever built it. Doing it twice changes
    /// nothing more.
    ///
    /// - A storage body whose variables are not all declared is given the
    ///   declarations it lacks (see [`declare_variables`]), with a warning.
    /// - An ADF body's variable with no `parameters.type` is given `text`
    ///   (see [`complete_variable_types`]), with a warning.
    ///
    /// # Errors
    ///
    /// Fails when an ADF body is not ADF JSON, or holds a variable node with
    /// no `parameters.name`, which Confluence answers with HTTP 500 (a
    /// `NullPointerException`) and no way to tell which node is at fault.
    pub fn prepared(self) -> Result<Self> {
        match self.representation {
            TemplateBody::Storage => {
                let (value, declared) = declare_variables(&self.value);
                if declared.is_empty() {
                    return Ok(self);
                }
                warnings::report(declared_warning(&declared));
                Ok(Self { value, ..self })
            }
            TemplateBody::Adf => {
                let mut doc = AdfDocument::from_json_str(&self.value)
                    .context("Failed to parse the template's ADF body")?;
                check_variable_names(&doc.content)?;
                let completed = complete_variable_types(&mut doc);
                if completed.is_empty() {
                    return Ok(self);
                }
                warnings::report(completed_warning(&completed));
                let value =
                    serde_json::to_string(&doc).context("Failed to serialize the template ADF")?;
                Ok(Self { value, ..self })
            }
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
    /// The ADF body and the storage body, each if Confluence sent it.
    pub(crate) fn adf_and_storage(self) -> (Option<String>, Option<String>) {
        (
            self.atlas_doc_format.map(|body| body.value),
            self.storage.map(|body| body.value),
        )
    }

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
    if !is_variable_node(node) {
        return None;
    }
    node.attrs
        .as_ref()?
        .get("parameters")?
        .get("name")?
        .as_str()
}

/// Whether `node` is an `inlineExtension` of a template variable's type and
/// key, whether or not it names the variable.
fn is_variable_node(node: &AdfNode) -> bool {
    node.node_type == "inlineExtension"
        && node.attrs.as_ref().is_some_and(|attrs| {
            attrs
                .get("extensionType")
                .and_then(serde_json::Value::as_str)
                == Some(TEMPLATE_EXTENSION_TYPE)
                && attrs
                    .get("extensionKey")
                    .and_then(serde_json::Value::as_str)
                    == Some(VARIABLE_EXTENSION_KEY)
        })
}

/// Refuses a template variable node in `nodes` that has no
/// `parameters.name`.
fn check_variable_names(nodes: &[AdfNode]) -> Result<()> {
    for node in nodes {
        if is_variable_node(node) && variable_name(node).is_none() {
            anyhow::bail!(
                "The template body holds a variable (an inlineExtension of type \
                 {TEMPLATE_EXTENSION_TYPE}, key {VARIABLE_EXTENSION_KEY}) with no \
                 `parameters.name`, which Confluence answers with HTTP 500 (a \
                 NullPointerException); give it a name"
            );
        }
        if let Some(content) = &node.content {
            check_variable_names(content)?;
        }
    }
    Ok(())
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

/// The warning for template variables the storage body used without
/// declaring, which are declared for it.
pub(crate) fn declared_warning(names: &[String]) -> String {
    format!(
        "template variable{} {} {} not declared in the storage body, which Confluence needs to \
         keep a variable, so {} declared as text",
        if names.len() == 1 { "" } else { "s" },
        names.join(", "),
        if names.len() == 1 { "was" } else { "were" },
        if names.len() == 1 {
            "it is"
        } else {
            "they are"
        },
    )
}

/// The warning for template variables with no type, which are given `text`.
pub(crate) fn completed_warning(names: &[String]) -> String {
    let many = names.len() != 1;
    format!(
        "template variable{} {} {} no `parameters.type`, which Confluence needs to keep a \
         variable, so {} given the type text",
        if many { "s" } else { "" },
        names.join(", "),
        if many { "have" } else { "has" },
        if many { "they are" } else { "it is" },
    )
}

/// `text` as one shell word.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The hint on how to declare the variables of template `id`, called `name`,
/// which its storage body uses without declaring: an update that gives no
/// body keeps the stored one, with its declarations added. Setting the name
/// to the one it has changes nothing else.
pub(crate) fn declare_hint(id: &str, name: &str) -> String {
    format!(
        "`confluence template update {id} --name {}` (its own name, and no `--file`) declares \
         them, and needs the right to edit the template",
        shell_quote(name)
    )
}

/// The warning for template variables that template `id`, called `name`,
/// uses in its storage body without declaring, which Confluence therefore
/// leaves out of its ADF.
pub(crate) fn undeclared_warning(id: &str, name: &str, names: &[String]) -> String {
    let many = names.len() != 1;
    format!(
        "template variable{} {} {} used but not declared in template {id}'s storage body, so \
         Confluence leaves {} out of its ADF and a page made from it has nothing there; {}",
        if many { "s" } else { "" },
        names.join(", "),
        if many { "are" } else { "is" },
        if many { "them" } else { "it" },
        declare_hint(id, name),
    )
}

/// The text of an XML attribute value, with its character and predefined
/// entities decoded. An entity it does not know is kept as written.
fn decode_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest.find(';').and_then(|end| {
            let entity = &rest[1..end];
            let ch = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .map(|hex| u32::from_str_radix(hex, 16))
                    .or_else(|| entity.strip_prefix('#').map(str::parse::<u32>))
                    .and_then(Result::ok)
                    .and_then(char::from_u32),
            };
            ch.map(|ch| (ch, end + 1))
        });
        if let Some((ch, len)) = decoded {
            out.push(ch);
            rest = &rest[len..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// `text` as the value of a double-quoted XML attribute.
fn escape_attribute(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// The value of attribute `name` in the start tag `tag` (the text between
/// `<` and `>`), as written: entities are not decoded.
fn tag_attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    while let Some(at) = rest.find(name) {
        let before_ok = rest[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_ascii_whitespace());
        let after = rest[at + name.len()..].trim_start();
        if before_ok {
            if let Some(value) = after.strip_prefix('=') {
                let value = value.trim_start();
                let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
                let value = &value[1..];
                return value.find(quote).map(|end| &value[..end]);
            }
        }
        rest = &rest[at + name.len()..];
    }
    None
}

/// What a storage body says about its template variables.
struct StorageVariables {
    /// The names declared in `<at:declarations>`, as text.
    declared: Vec<String>,
    /// The names `<at:var>` uses, as text, each once, in order.
    used: Vec<String>,
    /// Where the first `</at:declarations>` starts.
    declarations_end: Option<usize>,
    /// The first `<at:declarations />`, as the range of the tag.
    empty_declarations: Option<(usize, usize)>,
}

/// Scans a storage body for the variables it declares and uses.
fn scan_storage_variables(storage: &str) -> StorageVariables {
    let mut found = StorageVariables {
        declared: Vec::new(),
        used: Vec::new(),
        declarations_end: None,
        empty_declarations: None,
    };
    let mut in_declarations = false;
    let mut pos = 0;
    while let Some(offset) = storage[pos..].find('<') {
        let start = pos + offset;
        let rest = &storage[start..];
        if rest.starts_with("<![CDATA[") || rest.starts_with("<!--") {
            let end = if rest.starts_with("<!--") {
                "-->"
            } else {
                "]]>"
            };
            pos = rest
                .find(end)
                .map_or(storage.len(), |at| start + at + end.len());
            continue;
        }
        let Some(close) = rest.find('>') else {
            break;
        };
        let tag = rest[1..close].trim();
        pos = start + close + 1;
        if let Some(closing) = tag.strip_prefix('/') {
            if closing.trim() == "at:declarations" {
                if in_declarations && found.declarations_end.is_none() {
                    found.declarations_end = Some(start);
                }
                in_declarations = false;
            }
            continue;
        }
        let tag_name = tag
            .split(|c: char| c.is_ascii_whitespace() || c == '/')
            .next();
        if tag_name == Some("at:declarations") {
            in_declarations = !tag.ends_with('/');
            if !in_declarations && found.empty_declarations.is_none() {
                found.empty_declarations = Some((start, pos));
            }
            continue;
        }
        let Some(name) = tag_attribute(tag, "at:name").map(decode_entities) else {
            continue;
        };
        if in_declarations {
            found.declared.push(name);
        } else if tag_name == Some("at:var") && !found.used.contains(&name) {
            found.used.push(name);
        }
    }
    found
}

/// The names of the variables `storage` uses (`<at:var>`) without declaring
/// them in `<at:declarations>`, each once, in order. Confluence leaves such a
/// variable out of the template's ADF.
pub fn undeclared_variables(storage: &str) -> Vec<String> {
    let found = scan_storage_variables(storage);
    found
        .used
        .into_iter()
        .filter(|name| !found.declared.contains(name))
        .collect()
}

/// Declares, as text (`<at:string>`), each variable `storage` uses without
/// declaring. Returns the body and the names it declared; the body is
/// unchanged when there are none.
///
/// The declarations go into the body's `<at:declarations>` (which a
/// self-closing one is expanded into), or into one added ahead of the body.
/// A name is written as the value of a double-quoted attribute, so it stays
/// well-formed whatever it holds, and a body so declared declares nothing
/// more when given again.
pub fn declare_variables(storage: &str) -> (String, Vec<String>) {
    let found = scan_storage_variables(storage);
    let missing: Vec<String> = found
        .used
        .iter()
        .filter(|name| !found.declared.contains(name))
        .cloned()
        .collect();
    if missing.is_empty() {
        return (storage.to_string(), missing);
    }
    let declarations = missing
        .iter()
        .map(|name| format!("<at:string at:name=\"{}\" />", escape_attribute(name)))
        .collect::<Vec<_>>()
        .concat();
    let body = match (found.declarations_end, found.empty_declarations) {
        (Some(end), _) => format!("{}{declarations}{}", &storage[..end], &storage[end..]),
        (None, Some((start, end))) => format!(
            "{}<at:declarations>{declarations}</at:declarations>{}",
            &storage[..start],
            &storage[end..]
        ),
        (None, None) => format!("<at:declarations>{declarations}</at:declarations>{storage}"),
    };
    (body, missing)
}

/// Gives each template variable node in `doc` that has no `parameters.type`
/// the type `text`.
///
/// Returns the names of those it gave one, each once. Confluence answers a template create or update whose variable lacks one
/// with a `NullPointerException`.
pub fn complete_variable_types(doc: &mut AdfDocument) -> Vec<String> {
    fn complete(nodes: &mut [AdfNode], completed: &mut Vec<String>) {
        for node in nodes {
            if let Some(name) = variable_name(node).map(str::to_string) {
                if let Some(parameters) = node
                    .attrs
                    .as_mut()
                    .and_then(|attrs| attrs.get_mut("parameters"))
                    .and_then(serde_json::Value::as_object_mut)
                {
                    let typed = parameters
                        .get("type")
                        .is_some_and(|kind| kind.as_str().is_some_and(|kind| !kind.is_empty()));
                    if !typed {
                        parameters.insert("type".to_string(), "text".into());
                        if !completed.contains(&name) {
                            completed.push(name);
                        }
                    }
                }
            }
            if let Some(content) = &mut node.content {
                complete(content, completed);
            }
        }
    }
    let mut completed = Vec::new();
    complete(&mut doc.content, &mut completed);
    completed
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

    const USES_DATE: &str = r#"<p>Date: <at:var at:name="date" /></p>"#;

    #[test]
    fn undeclared_variables_lists_each_use_without_a_declaration_once() {
        assert!(undeclared_variables("<p>No variables</p>").is_empty());
        assert_eq!(undeclared_variables(USES_DATE), ["date"]);
        let twice = r#"<p><at:var at:name="a" /><at:var at:name="b"/><at:var at:name='a'/></p>"#;
        assert_eq!(undeclared_variables(twice), ["a", "b"]);
        let declared = format!(
            r#"<at:declarations><at:string at:name="date" /><at:list at:name="who"><at:option at:value="x" /></at:list></at:declarations>{USES_DATE}<p><at:var at:name="who" /><at:var at:name="other" /></p>"#
        );
        assert_eq!(undeclared_variables(&declared), ["other"]);
        // A variable named in a CDATA section or a comment is no use of it.
        let hidden = r#"<!-- <at:var at:name="a" /> --><![CDATA[<at:var at:name="b" />]]><p>x</p>"#;
        assert!(undeclared_variables(hidden).is_empty());
        // ...also when a `>` inside the section would end a tag if it were one.
        let hidden = r#"<![CDATA[ 1 > 0 <at:var at:name="b" /> ]]><!-- 1 > 0 <at:var at:name="c" /> --><p>x</p>"#;
        assert!(undeclared_variables(hidden).is_empty());
        let shown = r#"<![CDATA[ 1 > 0 ]]><p><at:var at:name="d" /></p>"#;
        assert_eq!(undeclared_variables(shown), ["d"]);
        // Anything unfinished or unnamed is left alone.
        assert!(undeclared_variables("<p>1 < 2").is_empty());
        assert!(undeclared_variables("<at:var /><at:var at:name />").is_empty());
        assert!(undeclared_variables("<!-- never closed").is_empty());
        assert!(undeclared_variables("<![CDATA[ never closed").is_empty());
    }

    #[test]
    fn declare_variables_adds_a_declarations_element() {
        let (body, declared) = declare_variables(USES_DATE);
        assert_eq!(
            body,
            format!(
                r#"<at:declarations><at:string at:name="date" /></at:declarations>{USES_DATE}"#
            )
        );
        assert_eq!(declared, ["date"]);
        assert!(undeclared_variables(&body).is_empty());
    }

    #[test]
    fn declare_variables_adds_to_the_declarations_it_finds() {
        let storage = format!(
            r#"<at:declarations><at:string at:name="a" /></at:declarations>{USES_DATE}<p><at:var at:name="a" /></p>"#
        );
        let (body, declared) = declare_variables(&storage);
        assert_eq!(
            body,
            format!(
                r#"<at:declarations><at:string at:name="a" /><at:string at:name="date" /></at:declarations>{USES_DATE}<p><at:var at:name="a" /></p>"#
            )
        );
        assert_eq!(declared, ["date"]);
    }

    #[test]
    fn declare_variables_leaves_a_declared_or_variable_free_body_as_it_is() {
        for storage in [
            "<p>x</p>",
            r#"<at:declarations><at:string at:name="date" /></at:declarations><p><at:var at:name="date" /></p>"#,
        ] {
            assert_eq!(declare_variables(storage), (storage.to_string(), vec![]));
        }
    }

    #[test]
    fn a_warning_names_the_variables_and_the_repair() {
        assert_eq!(
            declared_warning(&["a".to_string()]),
            "template variable a was not declared in the storage body, which Confluence needs to \
             keep a variable, so it is declared as text"
        );
        assert_eq!(
            declared_warning(&["a".to_string(), "b".to_string()]),
            "template variables a, b were not declared in the storage body, which Confluence \
             needs to keep a variable, so they are declared as text"
        );
        let one = undeclared_warning("7", "Retro", &["a".to_string()]);
        assert!(one.starts_with("template variable a is used but not declared in template 7's"));
        assert!(one.contains("leaves it out"), "{one}");
        assert!(
            one.ends_with(
                "`confluence template update 7 --name 'Retro'` (its own name, and no `--file`) \
                 declares them, and needs the right to edit the template"
            ),
            "{one}"
        );
        let two = undeclared_warning("7", "Retro", &["a".to_string(), "b".to_string()]);
        assert!(two.starts_with("template variables a, b are used but not declared"));
        assert!(two.contains("leaves them out"), "{two}");
        assert_eq!(
            declare_hint("7", "Bob's \"retro\" $HOME"),
            "`confluence template update 7 --name 'Bob'\\''s \"retro\" $HOME'` (its own name, \
             and no `--file`) declares them, and needs the right to edit the template"
        );
        assert_eq!(
            completed_warning(&["a".to_string()]),
            "template variable a has no `parameters.type`, which Confluence needs to keep a \
             variable, so it is given the type text"
        );
        assert_eq!(
            completed_warning(&["a".to_string(), "b".to_string()]),
            "template variables a, b have no `parameters.type`, which Confluence needs to keep a \
             variable, so they are given the type text"
        );
    }

    #[test]
    fn complete_variable_types_gives_a_variable_without_one_the_type_text() {
        let untyped = json!({"type": "inlineExtension", "attrs": {
            "extensionType": TEMPLATE_EXTENSION_TYPE,
            "extensionKey": VARIABLE_EXTENSION_KEY,
            "parameters": {"name": "who"}
        }});
        let empty_type = json!({"type": "inlineExtension", "attrs": {
            "extensionType": TEMPLATE_EXTENSION_TYPE,
            "extensionKey": VARIABLE_EXTENSION_KEY,
            "parameters": {"name": "empty", "type": ""}
        }});
        let mut list = variable("list");
        list["attrs"]["parameters"]["type"] = json!("list");
        let other = json!({"type": "inlineExtension", "attrs": {
            "extensionType": "com.example", "extensionKey": "variable",
            "parameters": {"name": "other"}
        }});
        let mut doc = doc(json!([
            {"type": "paragraph", "content": [untyped, empty_type, list, other]},
            {"type": "bulletList", "content": [{"type": "listItem", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "x"}]}
            ]}]}
        ]));
        complete_variable_types(&mut doc);
        let types: Vec<_> = doc.content[0]
            .content
            .as_ref()
            .unwrap()
            .iter()
            .map(|node| {
                node.attrs.as_ref().unwrap()["parameters"]
                    .get("type")
                    .cloned()
            })
            .collect();
        assert_eq!(
            types,
            [
                Some(json!("text")),
                Some(json!("text")),
                Some(json!("list")),
                None
            ]
        );
    }

    #[test]
    fn complete_variable_types_reaches_a_variable_in_a_list() {
        let mut node = variable("deep");
        node["attrs"]["parameters"] = json!({"name": "deep"});
        let mut doc = doc(json!([{"type": "bulletList", "content": [{
            "type": "listItem", "content": [{"type": "paragraph", "content": [node]}]
        }]}]));
        complete_variable_types(&mut doc);
        let json = serde_json::to_value(&doc).unwrap();
        assert_eq!(
            json["content"][0]["content"][0]["content"][0]["content"][0]["attrs"]["parameters"],
            json!({"name": "deep", "type": "text"})
        );
    }

    #[test]
    fn template_body_input_types_a_variable_in_jfm_and_adf() {
        let jfm = "Date: :extension[]{type=com.atlassian.confluence.template key=variable \
                   params='{\"name\":\"date\"}'}\n";
        let adf = json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{
                "type": "inlineExtension", "attrs": {
                    "extensionType": TEMPLATE_EXTENSION_TYPE,
                    "extensionKey": VARIABLE_EXTENSION_KEY,
                    "parameters": {"name": "date"}
                }
            }]}
        ]})
        .to_string();
        for (format, raw) in [
            (TemplateFormat::Jfm, jfm),
            (TemplateFormat::Adf, adf.as_str()),
        ] {
            let body = TemplateBodyInput::parse(format, raw).unwrap();
            assert_eq!(body.representation, TemplateBody::Adf);
            let sent: serde_json::Value = serde_json::from_str(&body.value).unwrap();
            assert_eq!(
                sent["content"][0]["content"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["attrs"]["parameters"],
                json!({"name": "date", "type": "text"}),
                "{format:?}"
            );
        }
    }

    #[test]
    fn template_body_input_declares_the_variables_of_a_storage_body() {
        let (body, reported) = warnings::collect_sync(|| {
            TemplateBodyInput::parse(TemplateFormat::Storage, USES_DATE).unwrap()
        });
        assert_eq!(body.representation, TemplateBody::Storage);
        assert_eq!(
            body.value,
            format!(
                r#"<at:declarations><at:string at:name="date" /></at:declarations>{USES_DATE}"#
            )
        );
        assert_eq!(reported, [declared_warning(&["date".to_string()])]);
        let (_, reported) = warnings::collect_sync(|| {
            TemplateBodyInput::parse(TemplateFormat::Storage, &body.value).unwrap()
        });
        assert!(reported.is_empty());
    }

    /// Fails unless every attribute in `storage`'s declarations is a quoted value that
    /// holds no raw `"`, `<` or `&` other than as an entity.
    fn assert_attributes_well_formed(storage: &str) {
        let start = storage.find("<at:declarations>").unwrap();
        let end = storage.find("</at:declarations>").unwrap();
        let mut rest = &storage[start..end];
        while let Some(at) = rest.find("at:name=\"") {
            let value = &rest[at + "at:name=\"".len()..];
            let end = value.find('"').expect("an unterminated attribute value");
            let value = &value[..end];
            assert!(!value.contains('<'), "{storage}");
            let mut entities = value.split('&');
            entities.next();
            for entity in entities {
                let (name, _) = entity.split_once(';').expect("a bare ampersand");
                assert!(matches!(name, "amp" | "lt" | "gt" | "quot"), "{storage}");
            }
            rest = &rest[at + 1..];
        }
    }

    #[test]
    fn declare_variables_escapes_the_names_it_writes() {
        let (body, declared) = declare_variables(r#"<p><at:var at:name='say "hi"'/></p>"#);
        assert_eq!(declared, ["say \"hi\""]);
        assert_eq!(
            body,
            r#"<at:declarations><at:string at:name="say &quot;hi&quot;" /></at:declarations><p><at:var at:name='say "hi"'/></p>"#
        );
        assert!(undeclared_variables(&body).is_empty());
    }

    #[test]
    fn declare_variables_is_well_formed_and_idempotent_for_any_name() {
        let names = [
            r#"at:name='say "hi"'"#,
            r#"at:name="it's""#,
            r#"at:name="two words""#,
            r#"at:name="a&amp;b""#,
            r#"at:name="&lt;x&gt;""#,
            r"at:name='&quot;q&quot; &apos;'",
            r#"at:name="&#65;&#x42;""#,
            r#"at:name="&nbsp;""#,
            r#"at:name="fish &amp chips""#,
            r#"at:name="caf\u{e9} \u{65e5}\u{672c}""#,
            r#"at:name="""#,
        ];
        for attribute in names {
            let storage = format!("<p>x <at:var {attribute} /></p>");
            let (body, declared) = declare_variables(&storage);
            assert_eq!(declared.len(), 1, "{storage}");
            assert_attributes_well_formed(&body);
            assert!(undeclared_variables(&body).is_empty(), "{body}");
            let (again, declared) = declare_variables(&body);
            assert_eq!(again, body, "{storage}");
            assert!(declared.is_empty(), "{storage}");
        }
    }

    #[test]
    fn a_name_matches_its_declaration_however_it_is_written() {
        let storage = r#"<at:declarations><at:string at:name="a&#38;b" /><at:string at:name='&lt;'/></at:declarations><p><at:var at:name="a&amp;b" /><at:var at:name="&#60;" /><at:var at:name="a&amp;b" /></p>"#;
        assert!(undeclared_variables(storage).is_empty());
        assert_eq!(declare_variables(storage).0, storage);
        let used = scan_storage_variables(storage).used;
        assert_eq!(used, ["a&b", "<"]);
    }

    #[test]
    fn declare_variables_expands_a_self_closing_declarations_element() {
        for empty in [
            "<at:declarations />",
            "<at:declarations/>",
            "<at:declarations  / >",
        ] {
            let storage = format!("{empty}{USES_DATE}");
            let (body, declared) = declare_variables(&storage);
            assert_eq!(declared, ["date"], "{empty}");
            assert_eq!(
                body,
                format!(
                    r#"<at:declarations><at:string at:name="date" /></at:declarations>{USES_DATE}"#
                ),
                "{empty}"
            );
            assert_eq!(body.matches("<at:declarations").count(), 1, "{empty}");
            assert_eq!(declare_variables(&body).0, body, "{empty}");
        }
        let (body, _) =
            declare_variables(r#"<h1>T</h1><at:declarations/><p><at:var at:name="a" /></p>"#);
        assert_eq!(
            body,
            r#"<h1>T</h1><at:declarations><at:string at:name="a" /></at:declarations><p><at:var at:name="a" /></p>"#
        );
        let (body, _) =
            declare_variables(&format!("<at:declarations></at:declarations>{USES_DATE}"));
        assert_eq!(body.matches("<at:declarations").count(), 1);
        assert!(undeclared_variables(&body).is_empty());
    }

    fn adf_body_with(node: &serde_json::Value) -> TemplateBodyInput {
        TemplateBodyInput {
            representation: TemplateBody::Adf,
            value: json!({"version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "x "}, node]}
            ]})
            .to_string(),
        }
    }

    #[test]
    fn prepared_repairs_a_body_built_by_hand() {
        let storage = TemplateBodyInput {
            representation: TemplateBody::Storage,
            value: USES_DATE.to_string(),
        };
        let (prepared, reported) = warnings::collect_sync(|| storage.prepared().unwrap());
        assert!(prepared.value.starts_with("<at:declarations>"));
        assert_eq!(reported, [declared_warning(&["date".to_string()])]);

        let untyped = json!({"type": "inlineExtension", "attrs": {
            "extensionType": TEMPLATE_EXTENSION_TYPE,
            "extensionKey": VARIABLE_EXTENSION_KEY,
            "parameters": {"name": "who"}
        }});
        let (prepared, reported) =
            warnings::collect_sync(|| adf_body_with(&untyped).prepared().unwrap());
        let sent: serde_json::Value = serde_json::from_str(&prepared.value).unwrap();
        assert_eq!(
            sent["content"][0]["content"][1]["attrs"]["parameters"],
            json!({"name": "who", "type": "text"})
        );
        assert_eq!(reported, [completed_warning(&["who".to_string()])]);

        // Prepared once is prepared: nothing changes and nothing is reported.
        let (again, reported) = warnings::collect_sync(|| prepared.clone().prepared().unwrap());
        assert_eq!(again, prepared);
        assert!(reported.is_empty(), "{reported:?}");
        let ok = adf_body_with(&variable("ok"));
        let (same, reported) = warnings::collect_sync(|| ok.clone().prepared().unwrap());
        assert_eq!(same, ok);
        assert!(reported.is_empty(), "{reported:?}");
    }

    #[test]
    fn prepared_refuses_a_variable_with_no_name() {
        let attrs = |parameters: serde_json::Value| {
            let mut attrs = json!({
                "extensionType": TEMPLATE_EXTENSION_TYPE,
                "extensionKey": VARIABLE_EXTENSION_KEY
            });
            if !parameters.is_null() {
                attrs["parameters"] = parameters;
            }
            json!({"type": "inlineExtension", "attrs": attrs})
        };
        for node in [
            attrs(json!(null)),
            attrs(json!({"type": "text"})),
            attrs(json!({"name": 7, "type": "text"})),
        ] {
            let err = adf_body_with(&node).prepared().unwrap_err().to_string();
            assert!(
                err.starts_with("The template body holds a variable (an inlineExtension of type "),
                "{err}"
            );
            assert!(err.contains("with no `parameters.name`"), "{err}");
        }
        // Also when it is nested.
        let nested = TemplateBodyInput {
            representation: TemplateBody::Adf,
            value: json!({"version": 1, "type": "doc", "content": [
                {"type": "bulletList", "content": [{"type": "listItem", "content": [
                    {"type": "paragraph", "content": [attrs(json!(null))]}
                ]}]}
            ]})
            .to_string(),
        };
        assert!(nested.prepared().is_err());
        // An extension of another kind is none of its business.
        let mut other = attrs(json!(null));
        other["attrs"]["extensionKey"] = json!("other");
        assert!(adf_body_with(&other).prepared().is_ok());
        let not_adf = TemplateBodyInput {
            representation: TemplateBody::Adf,
            value: "nope".to_string(),
        };
        assert_eq!(
            not_adf.prepared().unwrap_err().to_string(),
            "Failed to parse the template's ADF body"
        );
    }
}
