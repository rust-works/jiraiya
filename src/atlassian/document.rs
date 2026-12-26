//! JFM document format: YAML frontmatter + markdown body.
//!
//! Parses and renders documents in the format:
//! ```text
//! ---
//! type: jira
//! key: PROJ-123
//! summary: Issue title
//! ---
//!
//! Markdown body content here.
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::ops::Range;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_compare::held_digest;
use crate::atlassian::api::{ContentItem, ContentMetadata};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::convert::{adf_to_markdown, ends_in_lone_backslash};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::fence::{classify_lines, FenceLine};
use crate::atlassian::inline_comment::annotation_ids;
use crate::atlassian::jira_digest::{ReadDigest, StandardValues};
use crate::atlassian::jira_types::{JiraCustomField, JiraIssue};
use crate::atlassian::section_view::refuse_view;

/// A JFM document consisting of YAML frontmatter and a markdown body.
#[derive(Debug, Clone)]
pub struct JfmDocument {
    /// Parsed frontmatter metadata fields.
    pub frontmatter: JfmFrontmatter,

    /// Raw markdown body (not parsed — passed through to/from ADF conversion).
    pub body: String,
}

/// YAML frontmatter for a JFM document.
///
/// Dispatched by the `type` field to the appropriate backend-specific struct.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum JfmFrontmatter {
    /// JIRA issue frontmatter.
    #[serde(rename = "jira")]
    Jira(JiraFrontmatter),

    /// Confluence page or blog post frontmatter.
    #[serde(rename = "confluence")]
    Confluence(ConfluenceFrontmatter),
}

/// JIRA-specific frontmatter fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JiraFrontmatter {
    /// Atlassian instance base URL.
    pub instance: String,

    /// JIRA issue key (e.g., "PROJ-123"). Empty when creating a new issue.
    #[serde(default, deserialize_with = "deserialize_key")]
    pub key: String,

    /// Project key (e.g., "PROJ"). Used when creating issues without an existing key.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_project"
    )]
    pub project: Option<String>,

    /// Issue summary (title), read as written, even where YAML would read a
    /// number (`summary: 0x10` is `0x10`), as is every field here but
    /// `instance` and `custom_fields` (whose values keep only some spellings;
    /// see `keep_scalars_as_written`).
    #[serde(deserialize_with = "deserialize_summary")]
    pub summary: String,

    /// Issue status name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_status"
    )]
    pub status: Option<String>,

    /// Issue type name (Bug, Story, Task, etc.).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_issue_type"
    )]
    pub issue_type: Option<String>,

    /// Key of the parent issue: the epic of a story, or the issue a sub-task
    /// belongs to.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_parent"
    )]
    pub parent: Option<String>,

    /// Assignee display name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_assignee"
    )]
    pub assignee: Option<String>,

    /// Assignee account ID. A write or create that is given one assigns the
    /// issue to it, whatever `assignee` says.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_assignee_account_id"
    )]
    pub assignee_account_id: Option<String>,

    /// Reporter display name (read-only: a write warns when it changes).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_reporter"
    )]
    pub reporter: Option<String>,

    /// Reporter account ID (read-only, as `reporter` is).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_reporter_account_id"
    )]
    pub reporter_account_id: Option<String>,

    /// Priority name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_priority"
    )]
    pub priority: Option<String>,

    /// Labels applied to the issue, each read as written (`labels: [2024]`).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_labels"
    )]
    pub labels: Vec<String>,

    /// Scalar custom field values keyed by human-readable field name.
    ///
    /// Populated when the issue was fetched with `--fields` or
    /// `--all-fields`. Rich-text (ADF) custom fields are rendered into the
    /// document body as extra sections instead.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_fields: BTreeMap<String, serde_norway::Value>,

    /// Fingerprints of the writable fields as read, which a write compares
    /// with the issue's (rust-works/jiraiya#1008). Not written by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<Box<ReadDigest>>,
}

/// Lenient JIRA frontmatter used **only** by the `jira create` path.
///
/// Unlike [`JiraFrontmatter`] — which backs the strict read/write/edit
/// round-trip and requires `instance` and `summary` — every field here is
/// optional, so the create command can fall back to CLI flags for anything
/// the document omits (or accept a document with no frontmatter at all).
/// The client is built from auth config, not the document, so `instance` does
/// not route the create; it is checked against the site the issue is created
/// on (see [`crate::atlassian::create::DocumentSite`]). Keys no document may
/// carry are rejected before this type is built (see
/// [`crate::atlassian::create::resolve_jira_create`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct JiraCreateFrontmatter {
    /// Document type tag, when present. Used to reject `confluence` documents.
    pub r#type: Option<String>,

    /// Atlassian instance base URL of the site the document was read from.
    /// Empty when the document does not say.
    #[serde(deserialize_with = "deserialize_text")]
    pub instance: String,

    /// JIRA issue key (e.g., "PROJ-123"). The project is derived from it when
    /// no explicit project is given.
    #[serde(deserialize_with = "deserialize_key")]
    pub key: String,

    /// Project key (e.g., "PROJ").
    #[serde(deserialize_with = "deserialize_project")]
    pub project: Option<String>,

    /// Issue summary (title), read as written, even where YAML would read a
    /// number (`summary: 0x10` is `0x10`), as is every field here but
    /// `instance`, `type` and `custom_fields` (whose values keep only some
    /// spellings; see `keep_scalars_as_written`).
    #[serde(deserialize_with = "deserialize_optional_summary")]
    pub summary: Option<String>,

    /// Issue type name (Bug, Story, Task, etc.).
    #[serde(deserialize_with = "deserialize_issue_type")]
    pub issue_type: Option<String>,

    /// Key of the parent issue.
    #[serde(deserialize_with = "deserialize_parent")]
    pub parent: Option<String>,

    /// Status name, which a create cannot set.
    #[serde(deserialize_with = "deserialize_status")]
    pub status: Option<String>,

    /// Assignee display name or email.
    #[serde(deserialize_with = "deserialize_assignee")]
    pub assignee: Option<String>,

    /// Assignee account ID, which takes the place of `assignee` when given.
    #[serde(deserialize_with = "deserialize_assignee_account_id")]
    pub assignee_account_id: Option<String>,

    /// Reporter display name, which a create does not apply.
    #[serde(deserialize_with = "deserialize_reporter")]
    pub reporter: Option<String>,

    /// Reporter account ID, which a create does not apply.
    #[serde(deserialize_with = "deserialize_reporter_account_id")]
    pub reporter_account_id: Option<String>,

    /// Priority name.
    #[serde(deserialize_with = "deserialize_priority")]
    pub priority: Option<String>,

    /// Labels applied to the issue, each read as written.
    #[serde(deserialize_with = "deserialize_labels")]
    pub labels: Vec<String>,

    /// Scalar custom field values keyed by human-readable field name.
    pub custom_fields: BTreeMap<String, serde_norway::Value>,
}

/// Confluence-specific frontmatter fields.
///
/// Only `type` is required. `read` writes every key, but a document may leave
/// out `instance`, `title` and `space_key`, which then read as empty: a create
/// takes them from its flags or parameters, and a write does not check them.
/// IDs may be written as YAML strings or integers, and `version` as an integer
/// or a numeric string.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfluenceFrontmatter {
    /// Whether the document is a page's or a blog post's. Omitted for a page.
    #[serde(default, skip_serializing_if = "ConfluenceContentType::is_page")]
    pub content_type: ConfluenceContentType,

    /// Atlassian instance base URL. Empty when the document does not say.
    #[serde(default, deserialize_with = "deserialize_text")]
    pub instance: String,

    /// Confluence page ID, or the blog post ID of a blog post's document.
    /// Empty when creating new content.
    #[serde(default, deserialize_with = "deserialize_id")]
    pub page_id: String,

    /// Page title. Empty when the document does not say.
    #[serde(default, deserialize_with = "deserialize_title")]
    pub title: String,

    /// Space key (e.g., "ENG"). Empty when the document does not say.
    #[serde(default, deserialize_with = "deserialize_space_key")]
    pub space_key: String,

    /// Page status ("current" or "draft").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,

    /// Page version number.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_version"
    )]
    pub version: Option<u32>,

    /// Parent page ID.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_id"
    )]
    pub parent_id: Option<String>,

    /// For a live doc, a digest of the title and body as read. A live doc can
    /// be edited without a new version, so this, not [`Self::version`], says
    /// whether it has changed since (rust-works/jiraiya#736). Omitted for any
    /// other content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,

    /// The IDs of the inline-comment marks the body had when it was read,
    /// empty when it had none, so that a write can tell a mark the document
    /// never had from one removed from it (rust-works/jiraiya#1016). Not
    /// written by hand; `None` when the document does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_markers: Option<Vec<String>>,
}

/// Deserializes a string that a blank value (a YAML null) leaves empty.
fn deserialize_text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Reads a Confluence `title` or `space_key`, or a JIRA text field (`key`,
/// `project`, `summary`, `status`, `issue_type`, `parent`, `assignee`,
/// `assignee_account_id`, `reporter`, `reporter_account_id`, `priority`, or a
/// label): a string, or a scalar that YAML reads as a number
/// or a boolean (`title: 2024`), stringified. A null reads as `None`.
///
/// A stringified number or boolean may differ from what was written
/// (`title: 1.10` reads as `1.1`, `title: 0x10` as `16`), so a parse of the
/// frontmatter then restores the text as written with
/// [`ConfluenceFrontmatter::keep_text_as_written`] (or
/// [`JiraFrontmatter::keep_text_as_written`], through `WrittenJira`, which a
/// new JIRA text field must join).
struct TextVisitor {
    /// The key being read, named in errors.
    key: &'static str,
}

impl serde::de::Visitor<'_> for TextVisitor {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let article = if self.key.starts_with(['a', 'e', 'i', 'o', 'u']) {
            "an"
        } else {
            "a"
        };
        write!(formatter, "{article} {}, as text", self.key)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
}

/// Reads a scalar as the text it is written with: YAML hands a plain scalar
/// to a string deserializer as written, whatever it would otherwise read as.
/// A null reads as `None`; anything else is an error.
struct WrittenVisitor;

impl serde::de::Visitor<'_> for WrittenVisitor {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a scalar")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
}

/// Deserializes a scalar as written (see [`WrittenVisitor`]).
fn deserialize_written<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    deserializer.deserialize_str(WrittenVisitor)
}

/// Gives each boolean and whole number in `value`, which was parsed from
/// `yaml`, the text `yaml` writes it with, where that is not how the value
/// reads: YAML reads `0x10` as 16, `+5` as 5 and `True` as `true`, any of
/// which can name another version or label, or be written in its place (issue
/// #593).
///
/// A value written as it reads (`16`, `true`) is left as it is. So is a
/// decimal, which a field that takes text or a name refuses, and a raw ADF
/// document (a mapping with `type: doc`), whose values are JSON.
pub(crate) fn keep_scalars_as_written(value: &mut serde_norway::Value, yaml: &str) {
    use serde::de::DeserializeSeed;
    // The text has been parsed, so this does not fail.
    let _ = AsWritten(value).deserialize(serde_norway::Deserializer::from_str(yaml));
}

/// [`keep_scalars_as_written`] for a frontmatter's `custom_fields:`, the one
/// part of it parsed from `yaml` that is read as values rather than text.
fn keep_custom_fields_as_written(
    custom_fields: &mut BTreeMap<String, serde_norway::Value>,
    yaml: &str,
) {
    // An emptied `custom_fields:` is a null in the text, not a mapping.
    if custom_fields.is_empty() {
        return;
    }
    // The frontmatter as far as these fields go, for the two to be read along.
    let fields: serde_norway::Mapping = std::mem::take(custom_fields)
        .into_iter()
        .map(|(name, value)| (name.into(), value))
        .collect();
    let mut frontmatter = serde_norway::Value::Mapping(serde_norway::Mapping::from_iter([(
        "custom_fields".into(),
        serde_norway::Value::Mapping(fields),
    )]));
    keep_scalars_as_written(&mut frontmatter, yaml);
    custom_fields.extend(
        frontmatter["custom_fields"]
            .as_mapping()
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| Some((name.as_str()?.to_string(), value.clone()))),
    );
}

/// Reads the text a value was parsed from again, along the value's own shape,
/// to apply [`keep_scalars_as_written`]. Keys the value does not have are
/// passed over.
struct AsWritten<'a>(&'a mut serde_norway::Value);

impl<'de> serde::de::DeserializeSeed<'de> for AsWritten<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        use serde_norway::Value as Y;
        let read_as = match &*self.0 {
            Y::Bool(b) => b.to_string(),
            Y::Number(n) if !n.is_f64() => n.to_string(),
            Y::Sequence(_) => return deserializer.deserialize_seq(self),
            Y::Mapping(mapping) if mapping.get("type").and_then(Y::as_str) != Some("doc") => {
                return deserializer.deserialize_map(self);
            }
            _ => return serde::de::IgnoredAny::deserialize(deserializer).map(drop),
        };
        let written = deserialize_written(deserializer)?;
        if let Some(written) = written.filter(|written| *written != read_as) {
            *self.0 = Y::String(written);
        }
        Ok(())
    }
}

impl<'de> serde::de::Visitor<'de> for AsWritten<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the sequence or mapping that was parsed")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        for item in self.0.as_sequence_mut().into_iter().flatten() {
            seq.next_element_seed(AsWritten(item))?;
        }
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<serde_norway::Value>()? {
            match self.0.get_mut(&key) {
                Some(value) => map.next_value_seed(AsWritten(value))?,
                None => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

impl ConfluenceFrontmatter {
    /// Gives `title` and `space_key` the text `yaml`, the frontmatter they
    /// were parsed from, writes them with (issue #277).
    ///
    /// The frontmatter is read through a tagged enum or a YAML value, which
    /// hands an unquoted `title: 0x10` to [`TextVisitor`] as the number 16.
    /// Read on their own as strings, the keys give the text as written. A key
    /// that is empty (or null) is left alone.
    pub(crate) fn keep_text_as_written(&mut self, yaml: &str) {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Written {
            #[serde(deserialize_with = "deserialize_written")]
            title: Option<String>,
            #[serde(deserialize_with = "deserialize_written")]
            space_key: Option<String>,
        }
        // The frontmatter has been parsed, so this does not fail.
        let Ok(written) = serde_norway::from_str::<Written>(yaml) else {
            return;
        };
        for (value, written) in [
            (&mut self.title, written.title),
            (&mut self.space_key, written.space_key),
        ] {
            if let Some(written) = written.filter(|_| !value.is_empty()) {
                *value = written;
            }
        }
    }
}

/// A scalar read as written (see [`WrittenVisitor`]), `None` when null.
struct Written(Option<String>);

impl<'de> Deserialize<'de> for Written {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_written(deserializer).map(Self)
    }
}

/// The text fields of a JIRA frontmatter, as written (see
/// [`WrittenVisitor`]). A field is `None` when the frontmatter has none, or a
/// null one.
#[derive(Deserialize, Default)]
#[serde(default)]
struct WrittenJira {
    #[serde(deserialize_with = "deserialize_written")]
    key: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    summary: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    project: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    status: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    issue_type: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    parent: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    assignee: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    assignee_account_id: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    reporter: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    reporter_account_id: Option<String>,
    #[serde(deserialize_with = "deserialize_written")]
    priority: Option<String>,
    labels: Option<Vec<Written>>,
}

impl WrittenJira {
    /// Gives each of `fields` (`key`, `summary`, `project`, `status`,
    /// `issue_type`, `parent`, `assignee`, `assignee_account_id`, `reporter`,
    /// `reporter_account_id` and `priority`, in that order) and
    /// of `labels` the text `yaml`, the frontmatter they were parsed from,
    /// writes it with. A field that is absent or empty is left alone, and so
    /// is every field when `yaml` does not parse.
    fn restore(yaml: &str, fields: [Option<&mut String>; 11], labels: &mut [String]) {
        // The frontmatter has been parsed, so this does not fail.
        let Ok(written) = serde_norway::from_str::<Self>(yaml) else {
            return;
        };
        let texts = [
            written.key,
            written.summary,
            written.project,
            written.status,
            written.issue_type,
            written.parent,
            written.assignee,
            written.assignee_account_id,
            written.reporter,
            written.reporter_account_id,
            written.priority,
        ];
        let written_labels = written.labels.unwrap_or_default();
        let pairs = fields.into_iter().zip(texts).chain(
            labels
                .iter_mut()
                .map(Some)
                .zip(written_labels.into_iter().map(|label| label.0)),
        );
        for (value, written) in pairs {
            if let (Some(value), Some(written)) = (value.filter(|value| !value.is_empty()), written)
            {
                *value = written;
            }
        }
    }
}

impl JiraFrontmatter {
    /// Gives `summary`, `labels` and the other text fields the text `yaml`,
    /// the frontmatter they were parsed from, writes them with (issues #291
    /// and #299), as [`ConfluenceFrontmatter::keep_text_as_written`] does for
    /// a title. An empty value is left alone. The whole numbers and booleans
    /// of `custom_fields` are kept as written too (see
    /// [`keep_scalars_as_written`]).
    pub(crate) fn keep_text_as_written(&mut self, yaml: &str) {
        keep_custom_fields_as_written(&mut self.custom_fields, yaml);
        WrittenJira::restore(
            yaml,
            [
                Some(&mut self.key),
                Some(&mut self.summary),
                self.project.as_mut(),
                self.status.as_mut(),
                self.issue_type.as_mut(),
                self.parent.as_mut(),
                self.assignee.as_mut(),
                self.assignee_account_id.as_mut(),
                self.reporter.as_mut(),
                self.reporter_account_id.as_mut(),
                self.priority.as_mut(),
            ],
            &mut self.labels,
        );
    }
}

impl JiraCreateFrontmatter {
    /// Gives the text fields the text `yaml`, the frontmatter they were
    /// parsed from, writes them with (see
    /// [`JiraFrontmatter::keep_text_as_written`]).
    pub(crate) fn keep_text_as_written(&mut self, yaml: &str) {
        keep_custom_fields_as_written(&mut self.custom_fields, yaml);
        WrittenJira::restore(
            yaml,
            [
                Some(&mut self.key),
                self.summary.as_mut(),
                self.project.as_mut(),
                self.status.as_mut(),
                self.issue_type.as_mut(),
                self.parent.as_mut(),
                self.assignee.as_mut(),
                self.assignee_account_id.as_mut(),
                self.reporter.as_mut(),
                self.reporter_account_id.as_mut(),
                self.priority.as_mut(),
            ],
            &mut self.labels,
        );
    }
}

/// Defines, for each `name => "key"`, a deserializer of the JIRA text field
/// `key` (see [`TextVisitor`]) that reads `None` when null.
macro_rules! jira_text_deserializers {
    ($($name:ident => $key:literal),* $(,)?) => {$(
        #[doc = concat!("Deserializes a JIRA `", $key, "` (see [`TextVisitor`]), `None` when null.")]
        fn $name<'de, D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<String>, D::Error> {
            deserializer.deserialize_any(TextVisitor { key: $key })
        }
    )*};
}

jira_text_deserializers! {
    deserialize_optional_summary => "summary",
    deserialize_optional_key => "key",
    deserialize_project => "project",
    deserialize_status => "status",
    deserialize_issue_type => "issue_type",
    deserialize_parent => "parent",
    deserialize_assignee => "assignee",
    deserialize_assignee_account_id => "assignee_account_id",
    deserialize_reporter => "reporter",
    deserialize_reporter_account_id => "reporter_account_id",
    deserialize_priority => "priority",
}

/// Deserializes a JIRA `summary` (see [`TextVisitor`]), empty when null.
fn deserialize_summary<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    Ok(deserialize_optional_summary(deserializer)?.unwrap_or_default())
}

/// Deserializes a JIRA `key` (see [`TextVisitor`]), empty when null.
fn deserialize_key<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(deserialize_optional_key(deserializer)?.unwrap_or_default())
}

/// A JIRA label (see [`TextVisitor`]), empty when null, which the label
/// check then refuses.
struct Label(String);

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let label = deserializer.deserialize_any(TextVisitor { key: "label" })?;
        Ok(Self(label.unwrap_or_default()))
    }
}

/// Deserializes JIRA `labels`, each read as text (see [`Label`]).
fn deserialize_labels<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let labels = Vec::<Label>::deserialize(deserializer)?;
    Ok(labels.into_iter().map(|label| label.0).collect())
}

/// Deserializes `title` (see [`TextVisitor`]), empty when null.
fn deserialize_title<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    Ok(deserializer
        .deserialize_any(TextVisitor { key: "title" })?
        .unwrap_or_default())
}

/// Deserializes `space_key` (see [`TextVisitor`]), empty when null.
fn deserialize_space_key<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    Ok(deserializer
        .deserialize_any(TextVisitor { key: "space_key" })?
        .unwrap_or_default())
}

/// Reads a Confluence ID written as a string or a non-negative integer. A null
/// reads as `None`.
struct IdVisitor;

impl serde::de::Visitor<'_> for IdVisitor {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an ID, as a string or a non-negative integer")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Some(value.to_string()))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
        u64::try_from(value)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(value), &self))
            .and_then(|value| self.visit_u64(value))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
}

/// Deserializes `page_id`: a string or an integer, empty when null.
pub(crate) fn deserialize_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    Ok(deserializer.deserialize_any(IdVisitor)?.unwrap_or_default())
}

/// Deserializes an optional ID (`parent_id`, `comment_id`): a string or an
/// integer, `None` when null.
pub(crate) fn deserialize_optional_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    deserializer.deserialize_any(IdVisitor)
}

/// Reads a version number written as an integer or a numeric string. A null
/// or an empty string reads as `None`.
struct VersionVisitor;

impl serde::de::Visitor<'_> for VersionVisitor {
    type Value = Option<u32>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a version number")
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
        u32::try_from(value)
            .map(Some)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Unsigned(value), &self))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
        u64::try_from(value)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(value), &self))
            .and_then(|value| self.visit_u64(value))
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if value.trim().is_empty() {
            return Ok(None);
        }
        value
            .trim()
            .parse::<u32>()
            .map(Some)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Str(value), &self))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
}

/// Deserializes `version`: an integer or a numeric string, `None` when null.
pub(crate) fn deserialize_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    deserializer.deserialize_any(VersionVisitor)
}

impl JfmFrontmatter {
    /// Returns the Atlassian instance URL.
    pub fn instance(&self) -> &str {
        match self {
            Self::Jira(fm) => &fm.instance,
            Self::Confluence(fm) => &fm.instance,
        }
    }

    /// Returns the content identifier (JIRA key or Confluence page ID).
    pub fn id(&self) -> &str {
        match self {
            Self::Jira(fm) => &fm.key,
            Self::Confluence(fm) => &fm.page_id,
        }
    }

    /// Returns the content title (JIRA summary or Confluence page title).
    pub fn title(&self) -> &str {
        match self {
            Self::Jira(fm) => &fm.summary,
            Self::Confluence(fm) => &fm.title,
        }
    }

    /// Returns the document type name.
    pub fn doc_type(&self) -> &str {
        match self {
            Self::Jira(_) => "jira",
            Self::Confluence(_) => "confluence",
        }
    }

    /// Returns the JIRA custom field scalar map, or `None` when the
    /// frontmatter is not a JIRA variant.
    pub fn jira_custom_fields(&self) -> Option<&BTreeMap<String, serde_norway::Value>> {
        match self {
            Self::Jira(fm) => Some(&fm.custom_fields),
            Self::Confluence(_) => None,
        }
    }
}

/// Converts a [`JiraIssue`] into a [`JfmDocument`] with YAML frontmatter.
///
/// Custom fields present on the issue are partitioned: rich-text (ADF)
/// fields become additional JFM sections appended to the body (prefixed
/// with an HTML-comment tag so the `write` round-trip can identify them),
/// while scalar fields are serialized into the frontmatter's
/// `custom_fields` map keyed by human-readable name, or by ID where several
/// fields of the issue share one.
pub fn issue_to_jfm_document(issue: &JiraIssue, instance_url: &str) -> Result<JfmDocument> {
    issue_to_jfm_document_keyed(issue, instance_url, &BTreeSet::new(), false)
}

/// As [`issue_to_jfm_document`], saying in the `digest` whether `issue` was
/// read with every field, and keying by ID also the fields of `by_id`: those
/// whose name another field of the site has (see
/// [`ids_to_key_by`](crate::atlassian::custom_fields::ids_to_key_by)).
pub(crate) fn issue_to_jfm_document_keyed(
    issue: &JiraIssue,
    instance_url: &str,
    by_id: &BTreeSet<String>,
    all_fields: bool,
) -> Result<JfmDocument> {
    let mut body = if let Some(ref adf_value) = issue.description_adf {
        let adf_doc: AdfDocument =
            serde_json::from_value(adf_value.clone()).context("Failed to parse ADF description")?;
        adf_to_markdown(&adf_doc)?
    } else {
        String::new()
    };

    let mut custom_scalars: BTreeMap<String, serde_norway::Value> = BTreeMap::new();
    // The parent and the reporter have frontmatter keys of their own.
    let rendered: Vec<&JiraCustomField> = issue
        .custom_fields
        .iter()
        .filter(|f| !matches!(f.id.as_str(), "parent" | "reporter"))
        .collect();
    for field in &rendered {
        // Fields that share a name are keyed by ID, or all but one would be
        // lost from the map.
        let shared = by_id.contains(&field.id)
            || rendered
                .iter()
                .any(|other| other.name == field.name && other.id != field.id);
        let key = if shared { &field.id } else { &field.name };
        render_custom_field(field, key, &mut body, &mut custom_scalars)?;
    }

    let mut digest = ReadDigest::of_issue(issue, instance_url);
    digest.all_fields = all_fields;
    Ok(JfmDocument {
        frontmatter: JfmFrontmatter::Jira(JiraFrontmatter {
            digest: Some(Box::new(digest)),
            instance: instance_url.to_string(),
            key: issue.key.clone(),
            project: None,
            summary: issue.summary.clone(),
            status: issue.status.clone(),
            issue_type: issue.issue_type.clone(),
            parent: issue.parent.clone(),
            assignee: issue.assignee.clone(),
            assignee_account_id: issue.assignee_account_id.clone(),
            reporter: issue.reporter.clone(),
            reporter_account_id: issue.reporter_account_id.clone(),
            priority: issue.priority.clone(),
            labels: issue.labels.clone(),
            custom_fields: custom_scalars,
        }),
        body,
    })
}

/// Renders a single custom field into either the body (rich text) or the
/// frontmatter scalar map, under `key`.
fn render_custom_field(
    field: &JiraCustomField,
    key: &str,
    body: &mut String,
    scalars: &mut BTreeMap<String, serde_norway::Value>,
) -> Result<()> {
    if is_adf_document(&field.value) {
        let adf_doc: AdfDocument = serde_json::from_value(field.value.clone())
            .with_context(|| format!("Failed to parse ADF value for {}", field.id))?;
        let section_md = adf_to_markdown(&adf_doc)?;
        append_custom_section(body, field, &section_md);
    } else if let Some(scalar) = extract_custom_field_scalar(&field.value) {
        scalars.insert(key.to_string(), scalar);
    }
    // Otherwise the field is null or an unrecognized shape — omit it.
    Ok(())
}

/// Appends a rich-text custom field to the body as a tagged section.
fn append_custom_section(body: &mut String, field: &JiraCustomField, section_md: &str) {
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    if !body.is_empty() {
        body.push('\n');
    }
    let _ = write!(
        body,
        "---\n<!-- field: {} ({}) -->\n\n{}",
        field.name, field.id, section_md
    );
    if !body.ends_with('\n') {
        body.push('\n');
    }
}

/// A single rich-text custom field section parsed out of a JFM body.
///
/// Emitted by [`issue_to_jfm_document`] via `append_custom_section` and
/// recovered by [`JfmDocument::split_custom_sections`] so the write path
/// can round-trip a field through `markdown_to_adf` for upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomFieldSection {
    /// Human-readable field name captured from the `<!-- field: Name (id) -->` tag.
    pub name: String,

    /// Stable field ID captured from the tag (e.g., `customfield_10088`).
    pub id: String,

    /// Markdown body of the section (no trailing newline guarantees).
    pub body: String,
}

/// Splits a JFM body into the primary body and any trailing custom-field
/// sections.
///
/// Recognizes the separator emitted by [`append_custom_section`]: a line
/// containing only `---` followed by a line matching
/// `<!-- field: <name> (<id>) -->`. Everything before the first such
/// separator is the primary body; each subsequent separator starts a new
/// section whose content runs up to the next separator (or end of input).
/// Lines inside a fenced code block are never separators.
pub(crate) fn split_custom_sections(body: &str) -> (String, Vec<CustomFieldSection>) {
    let markers = section_markers(body);
    if markers.is_empty() {
        return (body.to_string(), Vec::new());
    }

    let first_marker = markers[0].0;
    let main_body = trim_section_end(&body[..first_marker], true);

    let ranges = custom_section_ranges(body);
    let count = ranges.len();
    let sections = markers
        .into_iter()
        .zip(ranges)
        .enumerate()
        .map(|(i, ((_, _, name, id), range))| {
            let raw = body[range].trim_start_matches(['\r', '\n']);
            CustomFieldSection {
                name,
                id,
                body: trim_section_end(raw, i + 1 < count),
            }
        })
        .collect();

    (main_body, sections)
}

/// Where in `body` the content of each of its custom-field sections is, in the
/// order of [`split_custom_sections`]. What precedes the first is the primary
/// body, and its separator.
pub(crate) fn custom_section_ranges(body: &str) -> Vec<Range<usize>> {
    let markers = section_markers(body);
    let ends = markers
        .iter()
        .skip(1)
        .map(|marker| marker.0)
        .chain([body.len()]);
    markers
        .iter()
        .zip(ends)
        .map(|(marker, end)| marker.1..end)
        .collect()
}

/// The section separators of `body`, each with where it starts, where the
/// content of its section starts, and the name and ID of the field.
fn section_markers(body: &str) -> Vec<(usize, usize, String, String)> {
    // (marker_start, content_start, name, id)
    let mut markers: Vec<(usize, usize, String, String)> = Vec::new();
    let mut cursor = 0;
    // Where the current section's content starts, and which of its lines are
    // code: a marker quoted in a code block separates nothing.
    let mut section_start = 0;
    let mut kinds = classify_body(body);

    while cursor < body.len() {
        let Some(marker_start) = find_next_marker(body, cursor) else {
            break;
        };
        let line = body[section_start..marker_start].matches('\n').count();
        if kinds.get(line).is_some_and(|kind| *kind != FenceLine::Text) {
            cursor = marker_start + 3;
            continue;
        }

        // Require exactly "---" on its own line, followed by "\n" (or "\r\n").
        let after_dashes = marker_start + 3;
        let after_nl = if body[after_dashes..].starts_with("\r\n") {
            after_dashes + 2
        } else if body[after_dashes..].starts_with('\n') {
            after_dashes + 1
        } else {
            cursor = after_dashes;
            continue;
        };

        if let Some((name, id, content_start)) = parse_field_tag_line(body, after_nl) {
            markers.push((marker_start, content_start, name, id));
            cursor = content_start;
            section_start = content_start;
            kinds = classify_body(&body[section_start..]);
        } else {
            cursor = after_nl;
        }
    }

    markers
}

/// The text of the main body or of a section, without the line breaks that end
/// it.
///
/// Where it ends in a `\` with the empty lines after it by which an earlier
/// version's hardBreak is still told from a `\` of text (see the JFM
/// specification, "Hard breaks"), those lines are kept.
fn trim_section_end(chunk: &str, before_marker: bool) -> String {
    // Line endings are trimmed whole: a `\r` left on its own would end up in
    // the text.
    let trimmed = chunk.trim_end_matches(['\r', '\n']);
    // The blank line ahead of a marker belongs to the marker.
    let breaks = chunk[trimmed.len()..]
        .matches('\n')
        .count()
        .saturating_sub(usize::from(before_marker));
    if breaks >= 2 && ends_in_lone_backslash(trimmed) {
        format!("{trimmed}\n\n")
    } else {
        trimmed.to_string()
    }
}

/// Classifies the lines of a body, or of the rest of one, by whether they are
/// code.
fn classify_body(body: &str) -> Vec<FenceLine> {
    classify_lines(&body.split('\n').collect::<Vec<_>>())
}

/// Finds the next line-anchored `---` at or after `from`. A marker is
/// either at the very start of `body` or preceded by a newline.
fn find_next_marker(body: &str, from: usize) -> Option<usize> {
    if from == 0 && body.starts_with("---") {
        return Some(0);
    }
    body[from..]
        .find("\n---")
        .map(|rel| from + rel + 1)
        .filter(|p| *p + 3 <= body.len())
}

/// Parses an HTML-comment field tag at `start` and returns
/// `(name, id, content_start)` where `content_start` is the byte offset
/// immediately after the comment line's newline.
fn parse_field_tag_line(body: &str, start: usize) -> Option<(String, String, usize)> {
    let rest = body.get(start..)?;
    let line_end = rest.find('\n').unwrap_or(rest.len());
    let line = rest[..line_end].trim_end_matches('\r');

    let after_open = line.strip_prefix("<!--")?.trim_start();
    let after_field = after_open.strip_prefix("field:")?.trim_start();
    let close_idx = after_field.rfind("-->")?;
    let inner = after_field[..close_idx].trim_end();

    let paren_open = inner.rfind('(')?;
    let name = inner[..paren_open].trim().to_string();
    let rest_part = inner.get(paren_open + 1..)?;
    let paren_close = rest_part.rfind(')')?;
    let id = rest_part[..paren_close].trim().to_string();

    if name.is_empty() || id.is_empty() {
        return None;
    }

    let next_line_start = (start + line_end + 1).min(body.len());
    Some((name, id, next_line_start))
}

/// Returns `true` if `value` has the shape of an Atlassian Document Format
/// document (`{"type":"doc","version":_,"content":[...]}`).
pub(crate) fn is_adf_document(value: &serde_json::Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("type").and_then(|t| t.as_str()) == Some("doc")
        && obj.contains_key("version")
        && obj.contains_key("content")
}

/// Converts a custom field's raw JSON value into a scalar YAML
/// representation suitable for frontmatter serialization.
///
/// - Option/select objects (`{self, value, id}`) collapse to their
///   `value` string. Cascading-select objects that also carry a `child` option
///   (`{value, child: {value}}`) become `{value, child}`.
/// - User objects with an `accountId` (a user picker) become
///   `{name, account_id}`: the display name, when Jira gives one, and the
///   account ID. A user object without an account ID (a Server or Data Center
///   user) collapses to its `displayName`.
/// - Issue objects (a parent or another issue-link value) collapse to their
///   `key`, the form a write takes.
/// - Arrays recurse per element, dropping null/unknown entries.
/// - A component or version in an array collapses to its name, or to
///   `{name, id}` for an archived version and `{name}` for a name of digits
///   only; see [`NamedItem`].
/// - Primitives (bool/number/string) pass through unchanged.
/// - Unknown objects pass through as a structured YAML mapping.
/// - Null returns `None`.
pub(crate) fn extract_custom_field_scalar(
    value: &serde_json::Value,
) -> Option<serde_norway::Value> {
    use serde_json::Value as J;
    match value {
        J::Null => None,
        J::Bool(_) | J::Number(_) | J::String(_) => json_to_yaml(value),
        J::Array(items) => {
            let extracted: Vec<_> = items
                .iter()
                .filter_map(|item| match NamedItem::from_json(item) {
                    Some(named) => Some(named.to_document()),
                    None => extract_custom_field_scalar(item),
                })
                .collect();
            if extracted.is_empty() {
                None
            } else {
                Some(serde_norway::Value::Sequence(extracted))
            }
        }
        J::Object(map) => {
            if let Some(v) = map.get("value").and_then(|v| v.as_str()) {
                if let Some(child_v) = map.get("child").and_then(|child| {
                    child
                        .as_str()
                        .or_else(|| child.get("value").and_then(serde_json::Value::as_str))
                }) {
                    let mut cascading = serde_norway::Mapping::new();
                    cascading.insert("value".into(), v.into());
                    cascading.insert("child".into(), child_v.into());
                    Some(serde_norway::Value::Mapping(cascading))
                } else {
                    Some(serde_norway::Value::String(v.to_string()))
                }
            } else if let Some((account_id, name)) = user_account(value) {
                let mut user = serde_norway::Mapping::new();
                if let Some(name) = name {
                    user.insert("name".into(), name.into());
                }
                user.insert("account_id".into(), account_id.into());
                Some(serde_norway::Value::Mapping(user))
            } else if let Some(name) = map.get("displayName").and_then(|v| v.as_str()) {
                Some(serde_norway::Value::String(name.to_string()))
            } else if let Some(key) = issue_reference_key(map) {
                Some(serde_norway::Value::String(key.to_string()))
            } else {
                json_to_yaml(value)
            }
        }
    }
}

/// A component or a version as Jira gives one in a field value: an object with
/// an `id`, a `name` and a `self` link to a component or a version.
///
/// A list of them (Components, Fix versions, Affects versions or a
/// multi-version picker) is read as their names, which a write or a create
/// looks up among those its screen offers (issue #525).
#[derive(Debug, Clone, Copy)]
pub(crate) struct NamedItem<'a> {
    pub(crate) id: &'a str,
    pub(crate) name: &'a str,
    /// An archived version, which a screen can leave out of those it offers.
    archived: bool,
}

impl<'a> NamedItem<'a> {
    /// The component or version `value` is, or `None` for anything else.
    pub(crate) fn from_json(value: &'a serde_json::Value) -> Option<Self> {
        let map = value.as_object()?;
        let text = |key: &str| map.get(key).and_then(serde_json::Value::as_str);
        // `.../rest/api/3/version/10000`: the segment before the ID.
        let kind = text("self")?.rsplit('/').nth(1)?;
        if !matches!(kind, "component" | "version") {
            return None;
        }
        Some(Self {
            id: text("id")?,
            name: text("name")?,
            archived: map.get("archived").and_then(serde_json::Value::as_bool) == Some(true),
        })
    }

    /// The items of `value`, when it is a list of components or versions and
    /// nothing else. `None` for any other value, including an empty list.
    pub(crate) fn list(value: &'a serde_json::Value) -> Option<Vec<Self>> {
        value
            .as_array()
            .filter(|items| !items.is_empty())?
            .iter()
            .map(Self::from_json)
            .collect()
    }

    /// The item as a document lists it: its name. An archived version keeps
    /// its ID beside the name, since a screen that leaves it out of those it
    /// offers cannot look the name up. A name of digits only is written as
    /// `{name}`, since text of that shape is taken for an ID.
    fn to_document(self) -> serde_norway::Value {
        let digits = self.name.bytes().all(|b| b.is_ascii_digit());
        if !self.archived && !digits {
            return self.name.into();
        }
        let mut item = serde_norway::Mapping::new();
        item.insert("name".into(), self.name.into());
        if self.archived {
            item.insert("id".into(), self.id.into());
        }
        serde_norway::Value::Mapping(item)
    }
}

/// The account ID and display name of a user as Jira gives one in a field
/// value: an object with a non-empty `accountId` and either an `accountType`
/// or a `self` link to a user. `None` for anything else, including a user that
/// has no account ID and an app's own object that happens to hold an
/// `accountId`, which keeps all its keys.
pub(crate) fn user_account(value: &serde_json::Value) -> Option<(&str, Option<&str>)> {
    let map = value.as_object()?;
    let account_id = map.get("accountId")?.as_str().filter(|id| !id.is_empty())?;
    let typed = map
        .get("accountType")
        .is_some_and(serde_json::Value::is_string);
    let links_a_user = map
        .get("self")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|url| url.contains("/user"));
    if !(typed || links_a_user) {
        return None;
    }
    let name = map.get("displayName").and_then(serde_json::Value::as_str);
    Some((account_id, name))
}

/// The key of an object that is an issue: one with an issue key and either the
/// issue's `fields` or a `self` link to an issue. Other objects with a `key`,
/// such as projects or apps' own values, are not.
fn issue_reference_key(map: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    let key = map
        .get("key")?
        .as_str()
        .filter(|key| looks_like_issue_key(key))?;
    let has_fields = map.get("fields").is_some_and(serde_json::Value::is_object);
    let links_an_issue = map
        .get("self")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|url| url.contains("/issue/"));
    (has_fields || links_an_issue).then_some(key)
}

/// Whether `key` has the shape of an issue key (`PROJ-123`), as opposed to,
/// say, a project key.
fn looks_like_issue_key(key: &str) -> bool {
    key.rsplit_once('-').is_some_and(|(project, number)| {
        !project.is_empty()
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
            && project
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn json_to_yaml(value: &serde_json::Value) -> Option<serde_norway::Value> {
    serde_norway::to_value(value).ok()
}

/// Converts a [`ContentItem`] into a [`JfmDocument`] with YAML frontmatter.
///
/// Dispatches on the [`ContentMetadata`] variant to populate the correct
/// frontmatter fields for JIRA or Confluence content.
pub fn content_item_to_document(item: &ContentItem, instance_url: &str) -> Result<JfmDocument> {
    let mut comment_markers = None;
    let body = if let Some(ref adf_value) = item.body_adf {
        let adf_doc: AdfDocument =
            serde_json::from_value(adf_value.clone()).context("Failed to parse ADF description")?;
        comment_markers = Some(annotation_ids(&adf_doc));
        adf_to_markdown(&adf_doc)?
    } else {
        String::new()
    };

    let frontmatter = match &item.metadata {
        ContentMetadata::Jira {
            status,
            issue_type,
            assignee,
            assignee_account_id,
            reporter,
            reporter_account_id,
            priority,
            labels,
            parent,
        } => JfmFrontmatter::Jira(JiraFrontmatter {
            instance: instance_url.to_string(),
            key: item.id.clone(),
            project: None,
            summary: item.title.clone(),
            status: status.clone(),
            issue_type: issue_type.clone(),
            parent: parent.clone(),
            assignee: assignee.clone(),
            assignee_account_id: assignee_account_id.clone(),
            reporter: reporter.clone(),
            reporter_account_id: reporter_account_id.clone(),
            priority: priority.clone(),
            labels: labels.clone(),
            custom_fields: BTreeMap::new(),
            digest: Some(Box::new(ReadDigest::of_standard(
                instance_url,
                &item.id,
                &StandardValues {
                    summary: &item.title,
                    description: item.body_adf.as_ref(),
                    issue_type: issue_type.as_deref(),
                    priority: priority.as_deref(),
                    assignee: assignee_account_id.as_deref().or(assignee.as_deref()),
                    reporter: reporter_account_id.as_deref().or(reporter.as_deref()),
                    labels,
                    parent: parent.as_deref(),
                },
            ))),
        }),
        ContentMetadata::Confluence {
            content_type,
            space_key,
            status,
            version,
            parent_id,
            ..
        } => JfmFrontmatter::Confluence(ConfluenceFrontmatter {
            content_type: *content_type,
            instance: instance_url.to_string(),
            page_id: item.id.clone(),
            title: item.title.clone(),
            space_key: space_key.clone(),
            status: status.clone(),
            version: *version,
            parent_id: parent_id.clone(),
            digest: item
                .is_held_by_digest()
                .then(|| held_digest(Some(&item.title), item.body_adf.as_ref(), &item.id)),
            comment_markers,
        }),
    };

    Ok(JfmDocument { frontmatter, body })
}

/// Byte-order mark some editors put at the start of a UTF-8 file.
const BOM: char = '\u{feff}';

/// Removes a leading byte-order mark.
pub(crate) fn strip_bom(input: &str) -> &str {
    input.strip_prefix(BOM).unwrap_or(input)
}

/// Returns what follows the `---` line that opens a frontmatter block, or
/// `None` when the first line that is not blank is something else.
fn after_opening_delimiter(input: &str) -> Option<&str> {
    let trimmed = input.trim_start_matches(|c: char| c.is_whitespace() || c == BOM);
    let (first, rest) = trimmed.split_once('\n').unwrap_or((trimmed, ""));
    (first.trim_end() == "---").then_some(rest)
}

/// Whether `input` opens with a `---` line, and so has to be read as a document
/// wherever one is accepted. A byte-order mark and blank lines before it are
/// ignored.
#[cfg(any(feature = "mcp", test))]
pub(crate) fn opens_frontmatter(input: &str) -> bool {
    after_opening_delimiter(input).is_some()
}

/// Whether `input` opens with frontmatter that is recognisably JFM: it has a
/// `type: jira` or `type: confluence` line, or an `instance:` URL.
///
/// Anything else that starts with `---` is markdown that starts with a
/// horizontal rule.
pub(crate) fn declares_jfm_frontmatter(input: &str) -> bool {
    frontmatter_lines(input).any(|(key, value)| match key {
        "type" => matches!(value, "jira" | "confluence"),
        "instance" => value.starts_with("https://") || value.starts_with("http://"),
        _ => false,
    })
}

/// Whether `input` opens with frontmatter that has a `type: {wanted}` line.
pub(crate) fn frontmatter_declares_type(input: &str, wanted: &str) -> bool {
    frontmatter_lines(input).any(|(key, value)| key == "type" && value == wanted)
}

/// The `key: value` lines of the frontmatter `input` opens with, as they are
/// written, each value without its quotes and any comment. Empty when `input`
/// opens with no frontmatter.
pub(crate) fn frontmatter_lines(input: &str) -> impl Iterator<Item = (&str, &str)> {
    after_opening_delimiter(input)
        .unwrap_or_default()
        .lines()
        .take_while(|line| line.trim_end() != "---")
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let value = value.split(" #").next().unwrap_or_default();
            Some((key, value.trim().trim_matches(['"', '\''])))
        })
}

/// Returns the markdown to convert from `input`, for surfaces that take a body
/// alone: comments, descriptions and format conversion.
///
/// A whole JFM document, as `read` produces it, loses its frontmatter. Any other
/// input is returned as it is, without a byte-order mark. JFM frontmatter that
/// is unterminated or is not a YAML mapping is an error, so that it is never
/// sent as text.
pub(crate) fn markdown_body(input: &str) -> Result<String> {
    if !declares_jfm_frontmatter(input) {
        return Ok(strip_bom(input).to_string());
    }
    let (yaml, body) = split_frontmatter(input)?;
    if let Some(yaml) = yaml {
        serde_norway::from_str::<serde_norway::Mapping>(yaml)
            .context("Failed to parse JFM frontmatter YAML")?;
    }
    Ok(body)
}

/// Splits a JFM document into its raw frontmatter YAML (if present) and its
/// markdown body. A rendered view and a read of one section are refused (see
/// [`crate::atlassian::section_view`]).
///
/// The frontmatter opens with a `---` line, which may follow a byte-order mark
/// and blank lines, and closes with the next `---` line. Lines may end in LF or
/// CRLF.
///
/// Returns `(None, whole_input)`, less any byte-order mark, when `input` has no
/// opening delimiter: the entire input is the body. Returns `(Some(yaml), body)`
/// when a frontmatter block is present; an opening delimiter with no matching
/// closing one is an error.
///
/// This is the mechanical delimiter split only — it performs no typed
/// deserialization, so callers choose how strictly to interpret the
/// frontmatter: the strict round-trip via [`JfmDocument::parse`], or the
/// lenient flag-fallback on the `jira create` path.
pub(crate) fn split_frontmatter(input: &str) -> Result<(Option<&str>, String)> {
    // Neither view is a body, whatever it is given to.
    refuse_view(input)?;
    split_delimited(input)
}

/// [`split_frontmatter`] without its refusal of views, for the one place that
/// takes a section read.
pub(crate) fn split_delimited(input: &str) -> Result<(Option<&str>, String)> {
    let Some(rest) = after_opening_delimiter(input) else {
        return Ok((None, strip_bom(input).to_string()));
    };

    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let yaml = &rest[..offset];
            let yaml = yaml.strip_suffix('\n').unwrap_or(yaml);
            let yaml = yaml.strip_suffix('\r').unwrap_or(yaml);
            let body = rest[offset + line.len()..].to_string();
            return Ok((Some(yaml), body));
        }
        offset += line.len();
    }

    Err(
        AtlassianError::InvalidDocument("Missing closing '---' frontmatter delimiter".to_string())
            .into(),
    )
}

impl JfmDocument {
    /// Parses a JFM document from a string.
    ///
    /// Expects the format: `---\n<yaml frontmatter>\n---\n<markdown body>`
    pub fn parse(input: &str) -> Result<Self> {
        let (frontmatter_yaml, body) = split_frontmatter(input)?;
        let frontmatter_yaml = frontmatter_yaml.ok_or_else(|| {
            AtlassianError::InvalidDocument(
                "Document must start with '---' frontmatter delimiter".to_string(),
            )
        })?;

        let mut frontmatter: JfmFrontmatter = serde_norway::from_str(frontmatter_yaml)
            .context("Failed to parse JFM frontmatter YAML")?;
        match &mut frontmatter {
            JfmFrontmatter::Jira(jira) => jira.keep_text_as_written(frontmatter_yaml),
            JfmFrontmatter::Confluence(confluence) => {
                confluence.keep_text_as_written(frontmatter_yaml);
            }
        }

        Ok(Self { frontmatter, body })
    }

    /// Renders the document back to a string with YAML frontmatter and markdown body.
    pub fn render(&self) -> Result<String> {
        let frontmatter_yaml = serde_norway::to_string(&self.frontmatter)
            .context("Failed to serialize JFM frontmatter to YAML")?;

        let mut output = String::new();
        output.push_str("---\n");
        output.push_str(&frontmatter_yaml);
        output.push_str("---\n");
        if !self.body.is_empty() {
            output.push('\n');
            output.push_str(&self.body);
            // Ensure trailing newline
            if !self.body.ends_with('\n') {
                output.push('\n');
            }
        }

        Ok(output)
    }

    /// Splits the body into the primary markdown and any trailing custom-field
    /// sections emitted by the custom-field-aware read path.
    ///
    /// Non-destructive — returns owned strings and leaves `self.body`
    /// unchanged so `render()` continues to produce a lossless round-trip.
    pub fn split_custom_sections(&self) -> (String, Vec<CustomFieldSection>) {
        split_custom_sections(&self.body)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::match_wildcard_for_single_variants
)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic_document() {
        let input = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-123\nsummary: Fix the bug\n---\n\nThis is the description.\n";
        let doc = JfmDocument::parse(input).unwrap();
        assert_eq!(doc.frontmatter.doc_type(), "jira");
        assert_eq!(doc.frontmatter.id(), "PROJ-123");
        assert_eq!(doc.frontmatter.title(), "Fix the bug");
        assert_eq!(doc.body, "\nThis is the description.\n");
    }

    #[test]
    fn parse_with_optional_fields() {
        let input = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-456\nsummary: A story\nstatus: In Progress\nissue_type: Story\nassignee: Alice\npriority: High\nlabels:\n  - backend\n  - auth\n---\n\nDescription here.\n";
        let doc = JfmDocument::parse(input).unwrap();
        match &doc.frontmatter {
            JfmFrontmatter::Jira(fm) => {
                assert_eq!(fm.status.as_deref(), Some("In Progress"));
                assert_eq!(fm.issue_type.as_deref(), Some("Story"));
                assert_eq!(fm.assignee.as_deref(), Some("Alice"));
                assert_eq!(fm.priority.as_deref(), Some("High"));
                assert_eq!(fm.labels, vec!["backend", "auth"]);
            }
            _ => panic!("Expected Jira frontmatter"),
        }
    }

    #[test]
    fn parse_empty_body() {
        let input = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: Empty\n---\n";
        let doc = JfmDocument::parse(input).unwrap();
        assert_eq!(doc.body, "");
    }

    /// The ways an editor or a client can save the same document.
    fn resaved(document: &str) -> [String; 5] {
        let crlf = document.replace('\n', "\r\n");
        [
            format!("\u{feff}{document}"),
            format!("\n\n{document}"),
            format!("\r\n{crlf}"),
            format!("\u{feff}{crlf}"),
            crlf,
        ]
    }

    const DOCUMENT: &str =
        "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: T\n---\n\nBody\n";

    #[test]
    fn parse_tolerates_bom_crlf_and_leading_blank_lines() {
        for input in resaved(DOCUMENT) {
            let doc = JfmDocument::parse(&input).unwrap();
            assert_eq!(doc.frontmatter.title(), "T", "{input:?}");
            assert_eq!(doc.body.trim(), "Body", "{input:?}");
            assert!(opens_frontmatter(&input), "{input:?}");
            assert_eq!(markdown_body(&input).unwrap().trim(), "Body", "{input:?}");
        }
    }

    #[test]
    fn split_frontmatter_delimiters_are_whole_lines() {
        for input in ["----\nsummary: T\n---\n", "--- a\nsummary: T\n---\n"] {
            let (yaml, body) = split_frontmatter(input).unwrap();
            assert!(yaml.is_none(), "{input:?}");
            assert_eq!(body, input);
        }
        let (yaml, body) = split_frontmatter("---\na: 1\n---x\n----\n--- \nBody\n").unwrap();
        assert_eq!(yaml, Some("a: 1\n---x\n----"));
        assert_eq!(body, "Body\n");
        assert_eq!(split_frontmatter("---\n---\n").unwrap().0, Some(""));
        assert!(split_frontmatter("---").is_err());
    }

    #[test]
    fn split_frontmatter_drops_a_bom_from_bare_markdown() {
        let (yaml, body) = split_frontmatter("\u{feff}# Title\n").unwrap();
        assert!(yaml.is_none());
        assert_eq!(body, "# Title\n");
    }

    #[test]
    fn markdown_body_strips_only_jfm_frontmatter() {
        for frontmatter in [
            "type: confluence",
            "type: 'jira' # kept for reference",
            "instance: https://org.atlassian.net\ntitle: T",
        ] {
            let input = format!("---\n{frontmatter}\n---\nBody\n");
            assert_eq!(markdown_body(&input).unwrap(), "Body\n", "{input:?}");
        }
        // A horizontal rule, however much what follows looks like YAML.
        for input in [
            "---\n",
            "---\n\nText\n\n---\n",
            "---\nNote: read this\n---\n",
            "---\ntype: bug\n---\n",
            "---\ninstance: the third one\n---\n",
            "---\n\n---\ntype: jira\n",
            "Text\n\n---\ntype: jira\n---\n",
        ] {
            assert_eq!(markdown_body(input).unwrap(), input);
        }
        assert_eq!(markdown_body("\u{feff}Text").unwrap(), "Text");
    }

    /// The line breaks that end the main body and a section are trimmed, but
    /// not those by which an earlier version's final hardBreak is told from a
    /// `\` of text (rust-works/jiraiya#622).
    #[test]
    fn splitting_sections_keeps_an_earlier_versions_final_hard_break() {
        const TAG: &str = "<!-- field: AC (customfield_1) -->";
        for (body, main, section) in [
            // As earlier versions wrote a body and a section ending in one.
            (
                format!("a\\\n\n\n---\n{TAG}\n\nb\\\n\n\n---\n{TAG}\n\nc\\\n\n"),
                "a\\\n\n",
                ["b\\\n\n", "c\\\n\n"],
            ),
            // A `\` of text, with the usual blank lines.
            (
                format!("C:\\\n\n---\n{TAG}\n\nD:\\\n\n---\n{TAG}\n\nE:\\\n"),
                "C:\\",
                ["D:\\", "E:\\"],
            ),
            (
                format!("C:\\\r\n\r\n---\r\n{TAG}\r\n\r\nD:\\\r\n\r\n---\r\n{TAG}\r\n\r\nE:\\"),
                "C:\\",
                ["D:\\", "E:\\"],
            ),
            (
                format!("a\n\n\n\n---\n{TAG}\n\nb\n\n\n---\n{TAG}\n\nc\n\n\n"),
                "a",
                ["b", "c"],
            ),
        ] {
            let (found, sections) = split_custom_sections(&body);
            assert_eq!(found, main, "{body:?}");
            let bodies: Vec<&str> = sections.iter().map(|s| s.body.as_str()).collect();
            assert_eq!(bodies, section, "{body:?}");
        }
    }

    #[test]
    fn markdown_body_refuses_broken_frontmatter() {
        let unterminated = markdown_body("---\ntype: jira\n\nBody\n").unwrap_err();
        assert!(unterminated.to_string().contains("Missing closing"));
        // A missing closing line must not swallow the body up to a later rule.
        for yaml in ["type: jira\n\nBody\n", "type: jira\nsummary: a: b"] {
            let err = markdown_body(&format!("---\n{yaml}\n---\n")).unwrap_err();
            assert!(err.to_string().contains("frontmatter YAML"), "{err}");
        }
    }

    #[test]
    fn parse_body_with_triple_dashes() {
        let input = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: Dashes\n---\n\nContent with --- dashes in it.\n";
        let doc = JfmDocument::parse(input).unwrap();
        assert!(doc.body.contains("--- dashes"));
    }

    #[test]
    fn parse_missing_opening_delimiter() {
        let input = "type: jira\nkey: PROJ-1\n";
        let result = JfmDocument::parse(input);
        assert!(result.is_err());
    }

    #[test]
    fn parse_missing_closing_delimiter() {
        let input = "---\ntype: jira\nkey: PROJ-1\n";
        let result = JfmDocument::parse(input);
        assert!(result.is_err());
    }

    // ── split_frontmatter ──────────────────────────────────────────

    #[test]
    fn split_frontmatter_with_block() {
        let input = "---\nsummary: T\n---\nBody text\n";
        let (yaml, body) = split_frontmatter(input).unwrap();
        assert_eq!(yaml, Some("summary: T"));
        assert_eq!(body, "Body text\n");
    }

    #[test]
    fn split_frontmatter_without_block_returns_whole_input_as_body() {
        let input = "Just a plain markdown body.\n";
        let (yaml, body) = split_frontmatter(input).unwrap();
        assert!(yaml.is_none());
        assert_eq!(body, "Just a plain markdown body.\n");
    }

    #[test]
    fn split_frontmatter_missing_close_errors() {
        let input = "---\nsummary: T\n\nBody without a closing delimiter\n";
        let err = split_frontmatter(input).unwrap_err();
        assert!(err.to_string().contains("Missing closing"));
    }

    // ── JiraCreateFrontmatter ──────────────────────────────────────

    #[test]
    fn jira_create_frontmatter_tolerates_round_tripped_fields() {
        // A full round-tripped issue (instance/status/assignee present) must
        // parse.
        let yaml = "type: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nproject: PROJ\nsummary: Title\nstatus: Open\nassignee: alice\nlabels:\n  - a\n";
        let fm: JiraCreateFrontmatter = serde_norway::from_str(yaml).unwrap();
        assert_eq!(fm.r#type.as_deref(), Some("jira"));
        assert_eq!(fm.project.as_deref(), Some("PROJ"));
        assert_eq!(fm.summary.as_deref(), Some("Title"));
        assert_eq!(fm.status.as_deref(), Some("Open"));
        assert_eq!(fm.assignee.as_deref(), Some("alice"));
        assert_eq!(fm.labels, vec!["a"]);
    }

    #[test]
    fn jira_create_frontmatter_all_fields_optional() {
        let fm: JiraCreateFrontmatter = serde_norway::from_str("{}").unwrap();
        assert!(fm.r#type.is_none());
        assert!(fm.project.is_none());
        assert!(fm.summary.is_none());
        assert!(fm.labels.is_empty());
    }

    #[test]
    fn render_basic_document() {
        let doc = JfmDocument {
            frontmatter: JfmFrontmatter::Jira(JiraFrontmatter {
                instance: "https://org.atlassian.net".to_string(),
                key: "PROJ-123".to_string(),
                project: None,
                summary: "Fix the bug".to_string(),
                status: None,
                issue_type: None,
                parent: None,
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: vec![],
                custom_fields: BTreeMap::new(),
                digest: None,
            }),
            body: "Description here.".to_string(),
        };

        let output = doc.render().unwrap();
        assert!(output.starts_with("---\n"));
        assert!(output.contains("key: PROJ-123"));
        assert!(output.contains("summary: Fix the bug"));
        assert!(output.contains("---\n\nDescription here.\n"));
    }

    #[test]
    fn render_round_trip() {
        let doc = JfmDocument {
            frontmatter: JfmFrontmatter::Jira(JiraFrontmatter {
                instance: "https://org.atlassian.net".to_string(),
                key: "PROJ-789".to_string(),
                project: None,
                summary: "Round trip test".to_string(),
                status: Some("Open".to_string()),
                issue_type: Some("Bug".to_string()),
                parent: None,
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: vec!["test".to_string()],
                custom_fields: BTreeMap::new(),
                digest: None,
            }),
            body: "# Heading\n\nSome text.\n".to_string(),
        };

        let rendered = doc.render().unwrap();
        let restored = JfmDocument::parse(&rendered).unwrap();

        assert_eq!(doc.frontmatter.id(), restored.frontmatter.id());
        assert_eq!(doc.frontmatter.title(), restored.frontmatter.title());
        match &restored.frontmatter {
            JfmFrontmatter::Jira(fm) => {
                assert_eq!(fm.status.as_deref(), Some("Open"));
            }
            _ => panic!("Expected Jira frontmatter"),
        }
        assert!(restored.body.contains("# Heading"));
        assert!(restored.body.contains("Some text."));
    }

    // ── issue_to_jfm_document tests ─────────��─────────────────────────

    fn sample_issue() -> JiraIssue {
        JiraIssue {
            parent: None,
            key: "TEST-42".to_string(),
            summary: "Fix the widget".to_string(),
            description_adf: Some(serde_json::json!({
                "version": 1,
                "type": "doc",
                "content": [{
                    "type": "paragraph",
                    "content": [{"type": "text", "text": "Hello world"}]
                }]
            })),
            status: Some("Open".to_string()),
            issue_type: Some("Bug".to_string()),
            assignee: Some("Alice".to_string()),
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: Some("High".to_string()),
            labels: vec!["backend".to_string()],
            custom_fields: Vec::new(),
        }
    }

    #[test]
    fn issue_to_jfm_with_description() {
        let issue = sample_issue();
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        assert_eq!(doc.frontmatter.id(), "TEST-42");
        assert_eq!(doc.frontmatter.title(), "Fix the widget");
        match &doc.frontmatter {
            JfmFrontmatter::Jira(fm) => {
                assert_eq!(fm.status.as_deref(), Some("Open"));
                assert_eq!(fm.issue_type.as_deref(), Some("Bug"));
            }
            _ => panic!("Expected Jira frontmatter"),
        }
        assert!(doc.body.contains("Hello world"));
    }

    #[test]
    fn issue_to_jfm_gives_each_person_with_their_account_id() {
        // Issue #321. The second ID is all digits, as an older, hexadecimal
        // account ID can be, and must come back as written.
        let (alice, bob) = (
            "123456:00000000-0000-0000-0000-00000000000a",
            "123456789012345678901234",
        );
        let mut issue = sample_issue();
        issue.assignee_account_id = Some(alice.to_string());
        issue.reporter = Some("Bob".to_string());
        issue.reporter_account_id = Some(bob.to_string());
        // Read with `--all-fields`, the reporter is among the fields too.
        issue.custom_fields.push(JiraCustomField {
            id: "reporter".to_string(),
            name: "Reporter".to_string(),
            value: serde_json::json!({"displayName": "Bob", "accountId": bob}),
        });
        let rendered = issue_to_jfm_document(&issue, "https://org.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        assert!(
            rendered.contains(&format!("assignee: Alice\nassignee_account_id: {alice}\n")),
            "{rendered}"
        );
        assert!(!rendered.contains("custom_fields"), "{rendered}");

        // A field of its own named like the reporter keeps its name.
        issue.custom_fields.push(JiraCustomField {
            id: "customfield_1".to_string(),
            name: "Reporter".to_string(),
            value: serde_json::json!("text"),
        });
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        let fm = serde_json::to_value(&doc.frontmatter).unwrap();
        assert_eq!(fm["custom_fields"], serde_json::json!({"Reporter": "text"}));
        issue.custom_fields.pop();

        let parsed = JfmDocument::parse(&rendered).unwrap();
        let fm = serde_json::to_value(&parsed.frontmatter).unwrap();
        assert_eq!(fm["type"], "jira");
        assert_eq!(fm["assignee_account_id"], alice);
        assert_eq!(fm["reporter"], "Bob");
        assert_eq!(fm["reporter_account_id"], bob);
    }

    #[test]
    fn issue_to_jfm_gives_user_valued_custom_fields_with_their_account_ids() {
        // Issue #361.
        let mut issue = sample_issue();
        issue.custom_fields.push(JiraCustomField {
            id: "customfield_10100".to_string(),
            name: "Reviewer".to_string(),
            value: serde_json::json!({
                "accountId": "123456:00000000-0000-0000-0000-00000000000c",
                "displayName": "Carol",
                "accountType": "atlassian"
            }),
        });
        issue.custom_fields.push(JiraCustomField {
            id: "customfield_10101".to_string(),
            name: "Approvers".to_string(),
            value: serde_json::json!([{
                "accountId": "123456:00000000-0000-0000-0000-00000000000d",
                "displayName": "Dan",
                "accountType": "atlassian"
            }]),
        });
        let rendered = issue_to_jfm_document(&issue, "https://org.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        assert!(
            rendered.contains(
                "custom_fields:\n  Approvers:\n  - name: Dan\n    \
                 account_id: 123456:00000000-0000-0000-0000-00000000000d\n  \
                 Reviewer:\n    name: Carol\n    \
                 account_id: 123456:00000000-0000-0000-0000-00000000000c\n"
            ),
            "{rendered}"
        );
        let parsed = JfmDocument::parse(&rendered).unwrap();
        let fm = serde_json::to_value(&parsed.frontmatter).unwrap();
        assert_eq!(
            fm["custom_fields"]["Reviewer"],
            serde_json::json!({
                "name": "Carol",
                "account_id": "123456:00000000-0000-0000-0000-00000000000c"
            })
        );
    }

    #[test]
    fn issue_to_jfm_without_description() {
        let mut issue = sample_issue();
        issue.description_adf = None;
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        assert_eq!(doc.body, "");
    }

    #[test]
    fn issue_to_jfm_minimal_fields() {
        let issue = JiraIssue {
            parent: None,
            key: "MIN-1".to_string(),
            summary: "Minimal".to_string(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: Vec::new(),
        };
        let doc = issue_to_jfm_document(&issue, "https://test.atlassian.net").unwrap();
        assert_eq!(doc.frontmatter.instance(), "https://test.atlassian.net");
        match &doc.frontmatter {
            JfmFrontmatter::Jira(fm) => {
                assert!(fm.status.is_none());
                assert!(fm.labels.is_empty());
            }
            _ => panic!("Expected Jira frontmatter"),
        }
    }

    #[test]
    fn issue_to_jfm_renders_correctly() {
        let issue = sample_issue();
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        let rendered = doc.render().unwrap();
        assert!(rendered.starts_with("---\n"));
        assert!(rendered.contains("key: TEST-42"));
        assert!(rendered.contains("Hello world"));
    }

    #[test]
    fn render_skips_none_and_empty_fields() {
        let doc = JfmDocument {
            frontmatter: JfmFrontmatter::Jira(JiraFrontmatter {
                instance: "https://org.atlassian.net".to_string(),
                key: "PROJ-1".to_string(),
                project: None,
                summary: "Minimal".to_string(),
                status: None,
                issue_type: None,
                parent: None,
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: vec![],
                custom_fields: BTreeMap::new(),
                digest: None,
            }),
            body: String::new(),
        };

        let output = doc.render().unwrap();
        assert!(!output.contains("status:"));
        assert!(!output.contains("issue_type:"));
        assert!(!output.contains("labels:"));
    }

    // ── Custom field helpers ────────────────────────────────────────

    // ── append_custom_section ───────────────────────────────────────

    #[test]
    fn append_custom_section_adds_leading_newline_when_body_unterminated() {
        let mut body = String::from("No trailing newline");
        let field = JiraCustomField {
            id: "customfield_1".to_string(),
            name: "AC".to_string(),
            value: serde_json::Value::Null,
        };
        append_custom_section(&mut body, &field, "section body");
        assert!(body.starts_with("No trailing newline\n\n---\n"));
        assert!(body.ends_with('\n'));
    }

    #[test]
    fn append_custom_section_terminates_body_when_section_lacks_newline() {
        let mut body = String::from("Main body\n");
        let field = JiraCustomField {
            id: "customfield_1".to_string(),
            name: "AC".to_string(),
            value: serde_json::Value::Null,
        };
        append_custom_section(&mut body, &field, "no-trailing-nl");
        assert!(body.ends_with("no-trailing-nl\n"));
    }

    #[test]
    fn append_custom_section_into_empty_body_has_no_leading_blank_line() {
        let mut body = String::new();
        let field = JiraCustomField {
            id: "customfield_1".to_string(),
            name: "AC".to_string(),
            value: serde_json::Value::Null,
        };
        append_custom_section(&mut body, &field, "s\n");
        assert!(body.starts_with("---\n<!-- field: AC (customfield_1) -->\n\ns\n"));
    }

    #[test]
    fn jira_custom_fields_returns_none_for_confluence_frontmatter() {
        let fm = JfmFrontmatter::Confluence(ConfluenceFrontmatter {
            content_type: ConfluenceContentType::Page,
            instance: "https://org.atlassian.net".to_string(),
            page_id: "1".to_string(),
            title: "t".to_string(),
            space_key: "X".to_string(),
            status: None,
            version: None,
            parent_id: None,
            digest: None,
            comment_markers: None,
        });
        assert!(fm.jira_custom_fields().is_none());
    }

    #[test]
    fn jira_custom_fields_returns_scalars_for_jira_frontmatter() {
        let mut custom = BTreeMap::new();
        custom.insert("K".to_string(), serde_norway::Value::from("V"));
        let fm = JfmFrontmatter::Jira(JiraFrontmatter {
            instance: "https://org.atlassian.net".to_string(),
            key: "X-1".to_string(),
            project: None,
            summary: "s".to_string(),
            status: None,
            issue_type: None,
            parent: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: custom,
            digest: None,
        });
        let got = fm.jira_custom_fields().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got.get("K").unwrap(), &serde_norway::Value::from("V"));
    }

    #[test]
    fn is_adf_document_detects_doc_shape() {
        let adf = serde_json::json!({
            "type": "doc",
            "version": 1,
            "content": [{"type": "paragraph", "content": []}]
        });
        assert!(is_adf_document(&adf));
    }

    #[test]
    fn is_adf_document_rejects_scalar_and_other_objects() {
        assert!(!is_adf_document(&serde_json::json!("string")));
        assert!(!is_adf_document(&serde_json::json!(42)));
        assert!(!is_adf_document(&serde_json::json!({"type": "option"})));
        assert!(!is_adf_document(&serde_json::json!({
            "type": "doc", "version": 1
        })));
    }

    #[test]
    fn extract_scalar_passes_through_primitives() {
        assert_eq!(
            extract_custom_field_scalar(&serde_json::json!(7)),
            Some(serde_norway::Value::from(7_i64))
        );
        assert_eq!(
            extract_custom_field_scalar(&serde_json::json!("hello")),
            Some(serde_norway::Value::String("hello".to_string()))
        );
        assert_eq!(
            extract_custom_field_scalar(&serde_json::json!(true)),
            Some(serde_norway::Value::Bool(true))
        );
        assert_eq!(extract_custom_field_scalar(&serde_json::Value::Null), None);
    }

    #[test]
    fn extract_scalar_collapses_option_object_to_value_string() {
        let value = serde_json::json!({
            "self": "https://example.atlassian.net/rest/api/3/customFieldOption/12345",
            "value": "Unplanned",
            "id": "12345"
        });
        assert_eq!(
            extract_custom_field_scalar(&value),
            Some(serde_norway::Value::String("Unplanned".to_string()))
        );
    }

    #[test]
    fn extract_scalar_preserves_cascading_select_child() {
        let nested = serde_json::json!({
            "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10100",
            "value": "Europe",
            "id": "10100",
            "child": {
                "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10101",
                "value": "France",
                "id": "10101"
            }
        });
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&nested).unwrap()),
            "value: Europe\nchild: France\n"
        );
        // Flat `{value, child}` is idempotent (used by `jira_write::as_read`).
        let flat = serde_json::json!({"value": "Europe", "child": "France"});
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&flat).unwrap()),
            "value: Europe\nchild: France\n"
        );
        // A parent without a child (or `child: null`) stays a plain string.
        let parent_only = serde_json::json!({
            "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10100",
            "value": "Europe",
            "id": "10100",
            "child": null
        });
        assert_eq!(
            extract_custom_field_scalar(&parent_only),
            Some(serde_norway::Value::String("Europe".to_string()))
        );
    }

    /// The YAML a frontmatter value renders as.
    fn yaml_of(value: &serde_norway::Value) -> String {
        serde_norway::to_string(value).unwrap()
    }

    #[test]
    fn extract_scalar_gives_a_user_with_their_account_id() {
        // Issue #361: a user picker reads as the name and the account ID.
        let value = serde_json::json!({
            "accountId": "123456:00000000-0000-0000-0000-00000000000a",
            "displayName": "Alice",
            "emailAddress": "alice@example.com",
            "active": true,
            "accountType": "atlassian"
        });
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&value).unwrap()),
            "name: Alice\naccount_id: 123456:00000000-0000-0000-0000-00000000000a\n"
        );
        // Without a display name, the account ID alone.
        let unnamed = serde_json::json!({
            "accountId": "123456:00000000-0000-0000-0000-00000000000b",
            "accountType": "app"
        });
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&unnamed).unwrap()),
            "account_id: 123456:00000000-0000-0000-0000-00000000000b\n"
        );
        // An all-digit account ID stays text.
        let digits = serde_json::json!({
            "self": "https://example.atlassian.net/rest/api/3/user?accountId=123456789012345678901234",
            "accountId": "123456789012345678901234",
            "displayName": "Bob"
        });
        let extracted = extract_custom_field_scalar(&digits).unwrap();
        assert_eq!(
            extracted
                .get("account_id")
                .and_then(serde_norway::Value::as_str),
            Some("123456789012345678901234")
        );
    }

    #[test]
    fn extract_scalar_collapses_a_user_without_an_account_id_to_display_name() {
        // A Server or Data Center user has no account ID to carry; an empty
        // one is no account ID either.
        for value in [
            serde_json::json!({"name": "alice", "key": "JIRAUSER10000", "displayName": "Alice"}),
            serde_json::json!({"accountId": "", "displayName": "Alice", "accountType": "atlassian"}),
        ] {
            assert_eq!(
                extract_custom_field_scalar(&value),
                Some(serde_norway::Value::String("Alice".to_string())),
                "{value}"
            );
        }
    }

    #[test]
    fn extract_scalar_keeps_an_app_object_holding_an_account_id_whole() {
        // Not a user: no account type and no link to a user.
        let value = serde_json::json!({
            "accountId": "123456:00000000-0000-0000-0000-00000000000a",
            "team": "Platform",
            "self": "https://example.atlassian.net/rest/app/1/thing/7"
        });
        let extracted = extract_custom_field_scalar(&value).unwrap();
        assert_eq!(
            extracted.get("team").and_then(serde_norway::Value::as_str),
            Some("Platform")
        );
        assert!(extracted.get("account_id").is_none());
    }

    #[test]
    fn extract_scalar_gives_each_user_of_a_multi_user_picker() {
        let value = serde_json::json!([
            {"accountId": "123456:00000000-0000-0000-0000-00000000000a", "displayName": "Alice",
             "accountType": "atlassian"},
            {"accountId": "123456:00000000-0000-0000-0000-00000000000b", "displayName": "Bob",
             "accountType": "atlassian"}
        ]);
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&value).unwrap()),
            "- name: Alice\n  account_id: 123456:00000000-0000-0000-0000-00000000000a\n\
             - name: Bob\n  account_id: 123456:00000000-0000-0000-0000-00000000000b\n"
        );
    }

    #[test]
    fn extract_scalar_recurses_into_arrays_and_drops_nulls() {
        let value = serde_json::json!([
            {"value": "A"},
            null,
            {"displayName": "Bob"},
            42
        ]);
        let extracted = extract_custom_field_scalar(&value).unwrap();
        assert_eq!(
            extracted,
            serde_norway::Value::Sequence(vec![
                serde_norway::Value::String("A".to_string()),
                serde_norway::Value::String("Bob".to_string()),
                serde_norway::Value::from(42_i64),
            ])
        );
    }

    #[test]
    fn extract_scalar_collapses_an_issue_object_to_its_key() {
        // Issue #142: a parent or issue-link value reads as the key a write
        // takes, not as the whole issue.
        let value = serde_json::json!({
            "id": "10043",
            "key": "PROJ-37",
            "self": "https://example.atlassian.net/rest/api/3/issue/10043",
            "fields": {"summary": "Old epic", "status": {"name": "To Do"}}
        });
        assert_eq!(
            extract_custom_field_scalar(&value),
            Some(serde_norway::Value::String("PROJ-37".to_string()))
        );
        let linked = serde_json::json!({
            "id": "10043",
            "key": "PROJ-38",
            "self": "https://example.atlassian.net/rest/api/3/issue/10043"
        });
        assert_eq!(
            extract_custom_field_scalar(&linked),
            Some(serde_norway::Value::String("PROJ-38".to_string()))
        );
        // A project has a key too, but not an issue key; and an object with an
        // issue-like key that is not an issue stays whole.
        for other in [
            serde_json::json!({"id": "1", "key": "PROJ", "self": "u"}),
            serde_json::json!({"key": "ABC-12", "name": "An app's own value"}),
            serde_json::json!({"key": "ABC-12", "self": "https://x/rest/app/1/thing/12"}),
        ] {
            assert!(
                extract_custom_field_scalar(&other).unwrap().is_mapping(),
                "{other}"
            );
        }
    }

    #[test]
    fn looks_like_issue_key_accepts_only_issue_keys() {
        for key in ["PROJ-1", "AB2-123", "MY_PROJ-7"] {
            assert!(looks_like_issue_key(key), "{key}");
        }
        for key in ["PROJ", "PROJ-", "-1", "PROJ-1a", "PR OJ-1"] {
            assert!(!looks_like_issue_key(key), "{key}");
        }
    }

    #[test]
    fn a_parent_is_rendered_as_its_key_and_parsed_back() {
        // Issue #182: the parent is part of the document.
        let mut issue = sample_issue();
        issue.parent = Some("TEST-40".to_string());
        let rendered = issue_to_jfm_document(&issue, "https://org.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        assert!(rendered.contains("\nparent: TEST-40\n"), "{rendered}");
        let parsed = JfmDocument::parse(&rendered).unwrap().frontmatter;
        assert!(
            matches!(&parsed, JfmFrontmatter::Jira(fm) if fm.parent.as_deref() == Some("TEST-40")),
            "{parsed:?}"
        );

        // No parent, no line.
        let rendered = issue_to_jfm_document(&sample_issue(), "https://org.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        assert!(!rendered.contains("parent:"), "{rendered}");

        // A read that names the parent field does not list it again.
        let mut issue = sample_issue();
        issue.parent = Some("TEST-40".to_string());
        issue.custom_fields.push(JiraCustomField {
            id: "parent".to_string(),
            name: "Parent".to_string(),
            value: serde_json::json!({"id": "1", "key": "TEST-40", "fields": {}}),
        });
        let rendered = issue_to_jfm_document(&issue, "https://org.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        assert_eq!(rendered.matches("TEST-40").count(), 1, "{rendered}");
    }

    #[test]
    fn extract_scalar_gives_components_and_versions_by_name() {
        // Issue #525: whole objects were refused by a create.
        let value = serde_json::json!([
            {"self": "https://example.atlassian.net/rest/api/3/component/20", "id": "20",
             "name": "Backend", "description": "Server side"},
            {"self": "https://example.atlassian.net/rest/api/2/version/10200", "id": "10200",
             "name": "1.0", "archived": false, "released": true}
        ]);
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&value).unwrap()),
            "- Backend\n- '1.0'\n"
        );
        let held = NamedItem::list(&value).unwrap();
        assert_eq!(held.len(), 2);
        assert_eq!((held[0].id, held[0].name), ("20", "Backend"));
    }

    #[test]
    fn extract_scalar_keeps_the_id_of_an_archived_version() {
        let value = serde_json::json!([
            {"self": "https://example.atlassian.net/rest/api/3/version/10100", "id": "10100",
             "name": "0.9", "archived": true},
            {"self": "https://example.atlassian.net/rest/api/3/version/10200", "id": "10200",
             "name": "1.0", "archived": false}
        ]);
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&value).unwrap()),
            "- name: '0.9'\n  id: '10100'\n- '1.0'\n"
        );
    }

    #[test]
    fn extract_scalar_writes_a_name_of_digits_only_as_a_name() {
        // As text, `2024` would be taken for an ID where it is not listed.
        let value = serde_json::json!([
            {"self": "https://example.atlassian.net/rest/api/3/version/10100", "id": "10100",
             "name": "2024", "archived": false},
            {"self": "https://example.atlassian.net/rest/api/3/version/10200", "id": "10200",
             "name": "2023", "archived": true}
        ]);
        assert_eq!(
            yaml_of(&extract_custom_field_scalar(&value).unwrap()),
            "- name: '2024'\n- name: '2023'\n  id: '10200'\n"
        );
    }

    #[test]
    fn extract_scalar_keeps_other_named_objects_whole() {
        // Only components and versions are read by name: a group, a sprint,
        // an app's own object, and a single version picker's value keep every
        // key.
        let version = serde_json::json!({
            "self": "https://example.atlassian.net/rest/api/3/version/10200", "id": "10200",
            "name": "1.0"
        });
        assert!(extract_custom_field_scalar(&version).unwrap().is_mapping());
        for other in [
            serde_json::json!({
                "self": "https://example.atlassian.net/rest/api/3/group?groupId=a", "name": "g",
                "groupId": "a"
            }),
            serde_json::json!({"id": 5, "name": "Sprint 5", "state": "active"}),
            serde_json::json!({"id": "1", "name": "no link"}),
            serde_json::json!({"self": "nowhere", "id": "1", "name": "n"}),
            serde_json::json!({
                "self": "https://example.atlassian.net/rest/api/3/component/20", "name": "no ID"
            }),
            serde_json::json!({
                "self": "https://example.atlassian.net/rest/api/3/component/20", "id": "20"
            }),
        ] {
            assert!(NamedItem::from_json(&other).is_none(), "{other}");
            let list = serde_json::json!([other]);
            let extracted = extract_custom_field_scalar(&list).unwrap();
            assert!(extracted.as_sequence().unwrap()[0].is_mapping(), "{other}");
        }
        // A list is of named items only when all of it is.
        let mixed = serde_json::json!([version, "text"]);
        assert!(NamedItem::list(&mixed).is_none());
        assert!(NamedItem::list(&serde_json::json!([])).is_none());
        assert!(NamedItem::list(&version).is_none());
    }

    #[test]
    fn extract_scalar_empty_array_returns_none() {
        let value = serde_json::json!([null, null]);
        assert_eq!(extract_custom_field_scalar(&value), None);
    }

    #[test]
    fn issue_with_scalar_custom_field_goes_to_frontmatter() {
        let issue = JiraIssue {
            parent: None,
            key: "ACME-1".to_string(),
            summary: "S".to_string(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![JiraCustomField {
                id: "customfield_10001".to_string(),
                name: "Planned / Unplanned Work".to_string(),
                value: serde_json::json!({"value": "Unplanned", "id": "42"}),
            }],
        };
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        let rendered = doc.render().unwrap();
        assert!(rendered.contains("custom_fields:"));
        assert!(rendered.contains("Planned / Unplanned Work"));
        assert!(rendered.contains("Unplanned"));
        assert!(!rendered.contains("<!-- field:"));
    }

    #[test]
    fn issue_with_adf_custom_field_becomes_body_section() {
        let adf_value = serde_json::json!({
            "type": "doc",
            "version": 1,
            "content": [{
                "type": "paragraph",
                "content": [{"type": "text", "text": "Criterion one"}]
            }]
        });
        let issue = JiraIssue {
            parent: None,
            key: "ACME-1".to_string(),
            summary: "S".to_string(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![JiraCustomField {
                id: "customfield_10088".to_string(),
                name: "Acceptance Criteria".to_string(),
                value: adf_value,
            }],
        };
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        let rendered = doc.render().unwrap();
        assert!(rendered.contains("<!-- field: Acceptance Criteria (customfield_10088) -->"));
        assert!(rendered.contains("Criterion one"));
        assert!(!rendered.contains("custom_fields:"));
    }

    #[test]
    fn issue_with_mixed_custom_fields() {
        let adf_value = serde_json::json!({
            "type": "doc",
            "version": 1,
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "AC body"}]}]
        });
        let issue = JiraIssue {
            parent: None,
            key: "ACME-1".to_string(),
            summary: "S".to_string(),
            description_adf: Some(serde_json::json!({
                "type": "doc",
                "version": 1,
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Main"}]}]
            })),
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![
                JiraCustomField {
                    id: "customfield_10088".to_string(),
                    name: "Acceptance Criteria".to_string(),
                    value: adf_value,
                },
                JiraCustomField {
                    id: "customfield_10001".to_string(),
                    name: "Sprint Label".to_string(),
                    value: serde_json::json!("Q1"),
                },
            ],
        };
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        let rendered = doc.render().unwrap();
        assert!(rendered.contains("custom_fields:"));
        assert!(rendered.contains("Sprint Label: Q1"));
        assert!(rendered.contains("Main"));
        assert!(rendered.contains("<!-- field: Acceptance Criteria"));
        assert!(rendered.contains("AC body"));
    }

    // ── split_custom_sections ──────────────────────────────────────

    #[test]
    fn split_custom_sections_no_sections_returns_body_unchanged() {
        let (body, sections) = split_custom_sections("Hello world\n\nMore text\n");
        assert_eq!(body, "Hello world\n\nMore text\n");
        assert!(sections.is_empty());
    }

    #[test]
    fn split_custom_sections_extracts_single_section() {
        let input = "Main body\n\n---\n<!-- field: Acceptance Criteria (customfield_10088) -->\n\n- Item 1\n- Item 2\n";
        let (body, sections) = split_custom_sections(input);
        assert_eq!(body, "Main body");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].name, "Acceptance Criteria");
        assert_eq!(sections[0].id, "customfield_10088");
        assert_eq!(sections[0].body, "- Item 1\n- Item 2");
    }

    /// Issue #6: a marker quoted in a code block is code, in the main body and
    /// in a section.
    #[test]
    fn split_custom_sections_ignores_markers_in_code_blocks() {
        let quoted = "```\n---\n<!-- field: Quoted (customfield_9) -->\n```";
        let input = format!(
            "{quoted}\n\n---\n<!-- field: AC (customfield_1) -->\n\n{quoted}\n\n---\n<!-- field: Notes (customfield_2) -->\n\nNotes body\n"
        );
        let (body, sections) = split_custom_sections(&input);
        assert_eq!(body, quoted);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].id, "customfield_1");
        assert_eq!(sections[0].body, quoted);
        assert_eq!(sections[1].id, "customfield_2");
        assert_eq!(sections[1].body, "Notes body");
    }

    /// A fence that is never closed does not hide the sections after it.
    #[test]
    fn split_custom_sections_ignores_unclosed_fences() {
        let input = "```\n\n---\n<!-- field: AC (customfield_1) -->\n\nAC body\n";
        let (body, sections) = split_custom_sections(input);
        assert_eq!(body, "```");
        assert_eq!(sections.len(), 1);
    }

    #[test]
    fn split_custom_sections_extracts_multiple_sections() {
        let input = "Main\n\n---\n<!-- field: AC (customfield_1) -->\n\nAC body\n\n---\n<!-- field: Notes (customfield_2) -->\n\nNotes body\n";
        let (body, sections) = split_custom_sections(input);
        assert_eq!(body, "Main");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].id, "customfield_1");
        assert_eq!(sections[0].body, "AC body");
        assert_eq!(sections[1].id, "customfield_2");
        assert_eq!(sections[1].body, "Notes body");
    }

    #[test]
    fn split_custom_sections_preserves_triple_dashes_inside_body() {
        // A `---` without the follow-up comment tag is just content, not a
        // section separator.
        let input =
            "Before\n\n---\n\nStill body\n\n---\n<!-- field: AC (customfield_1) -->\n\nSection\n";
        let (body, sections) = split_custom_sections(input);
        assert!(body.contains("Still body"));
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].body, "Section");
    }

    #[test]
    fn split_custom_sections_body_starting_with_marker() {
        let input = "---\n<!-- field: AC (customfield_1) -->\n\nSection body\n";
        let (body, sections) = split_custom_sections(input);
        assert!(body.is_empty());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].id, "customfield_1");
        assert_eq!(sections[0].body, "Section body");
    }

    #[test]
    fn split_custom_sections_rejects_dash_sequence_without_newline() {
        // `---foo` on a line is not a valid marker.
        let input = "Before\n---foo\nMore\n---\n<!-- field: AC (customfield_1) -->\n\nS\n";
        let (body, sections) = split_custom_sections(input);
        assert!(body.contains("---foo"));
        assert!(body.contains("More"));
        assert_eq!(sections.len(), 1);
    }

    #[test]
    fn split_custom_sections_handles_crlf_line_endings() {
        let input = "Main\r\n\r\n---\r\n<!-- field: AC (customfield_1) -->\r\n\r\nSection\r\n";
        let (_body, sections) = split_custom_sections(input);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].name, "AC");
        assert_eq!(sections[0].id, "customfield_1");
    }

    #[test]
    fn split_custom_sections_rejects_malformed_field_tag() {
        // The `---` is present and line-anchored, but the next line is not a
        // proper `<!-- field: Name (id) -->` tag, so the section is treated
        // as plain body content.
        let input = "Before\n\n---\n<!-- not a field tag -->\n\nStill body\n";
        let (body, sections) = split_custom_sections(input);
        assert!(body.contains("<!-- not a field tag -->"));
        assert!(sections.is_empty());
    }

    #[test]
    fn split_custom_sections_roundtrips_through_render() {
        let issue = JiraIssue {
            parent: None,
            key: "TEST-1".to_string(),
            summary: "S".to_string(),
            description_adf: Some(serde_json::json!({
                "type": "doc", "version": 1,
                "content": [{"type":"paragraph","content":[{"type":"text","text":"Main"}]}]
            })),
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![JiraCustomField {
                id: "customfield_10088".to_string(),
                name: "Acceptance Criteria".to_string(),
                value: serde_json::json!({
                    "type": "doc", "version": 1,
                    "content": [{"type":"paragraph","content":[{"type":"text","text":"AC line"}]}]
                }),
            }],
        };
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        let rendered = doc.render().unwrap();
        let reparsed = JfmDocument::parse(&rendered).unwrap();
        let (body, sections) = reparsed.split_custom_sections();
        assert!(body.contains("Main"));
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].id, "customfield_10088");
        assert_eq!(sections[0].name, "Acceptance Criteria");
        assert!(sections[0].body.contains("AC line"));
    }

    #[test]
    fn custom_fields_sharing_a_name_are_keyed_by_id() {
        let mut issue = sample_issue();
        issue.custom_fields = ["customfield_1", "customfield_2", "customfield_3"]
            .into_iter()
            .zip(["Team", "Team", "Points"])
            .map(|(id, name)| JiraCustomField {
                id: id.to_string(),
                name: name.to_string(),
                value: serde_json::json!(id),
            })
            .collect();
        let doc = issue_to_jfm_document(&issue, "https://example.atlassian.net").unwrap();
        let keys: Vec<_> = doc
            .frontmatter
            .jira_custom_fields()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(keys, ["Points", "customfield_1", "customfield_2"]);
    }

    #[test]
    fn issue_with_null_custom_field_is_omitted() {
        let issue = JiraIssue {
            parent: None,
            key: "ACME-1".to_string(),
            summary: "S".to_string(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![JiraCustomField {
                id: "customfield_99".to_string(),
                name: "Empty Field".to_string(),
                value: serde_json::Value::Null,
            }],
        };
        let doc = issue_to_jfm_document(&issue, "https://org.atlassian.net").unwrap();
        let rendered = doc.render().unwrap();
        assert!(!rendered.contains("custom_fields:"));
        assert!(!rendered.contains("Empty Field"));
    }

    // ── Confluence frontmatter tests ───���─────────────────────────────

    #[test]
    fn parse_confluence_document() {
        let input = "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '12345'\ntitle: Architecture Overview\nspace_key: ENG\nstatus: current\nversion: 7\n---\n\nPage body here.\n";
        let doc = JfmDocument::parse(input).unwrap();
        assert_eq!(doc.frontmatter.doc_type(), "confluence");
        assert_eq!(doc.frontmatter.id(), "12345");
        assert_eq!(doc.frontmatter.title(), "Architecture Overview");
        match &doc.frontmatter {
            JfmFrontmatter::Confluence(fm) => {
                assert_eq!(fm.space_key, "ENG");
                assert_eq!(fm.status.as_deref(), Some("current"));
                assert_eq!(fm.version, Some(7));
            }
            _ => panic!("Expected Confluence frontmatter"),
        }
    }

    #[test]
    fn render_confluence_document() {
        let doc = JfmDocument {
            frontmatter: JfmFrontmatter::Confluence(ConfluenceFrontmatter {
                content_type: ConfluenceContentType::Page,
                instance: "https://org.atlassian.net".to_string(),
                page_id: "12345".to_string(),
                title: "Architecture Overview".to_string(),
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(7),
                parent_id: None,
                digest: None,
                comment_markers: None,
            }),
            body: "Page body here.\n".to_string(),
        };

        let output = doc.render().unwrap();
        assert!(output.starts_with("---\n"));
        assert!(output.contains("type: confluence"));
        assert!(output.contains("page_id:"));
        assert!(output.contains("space_key: ENG"));
        assert!(output.contains("Page body here."));
    }

    #[test]
    fn confluence_round_trip() {
        let doc = JfmDocument {
            frontmatter: JfmFrontmatter::Confluence(ConfluenceFrontmatter {
                content_type: ConfluenceContentType::Page,
                instance: "https://org.atlassian.net".to_string(),
                page_id: "99999".to_string(),
                title: "Round trip".to_string(),
                space_key: "DEV".to_string(),
                status: None,
                version: Some(3),
                parent_id: Some("88888".to_string()),
                digest: None,
                comment_markers: None,
            }),
            body: "Content.\n".to_string(),
        };

        let rendered = doc.render().unwrap();
        let restored = JfmDocument::parse(&rendered).unwrap();
        assert_eq!(restored.frontmatter.id(), "99999");
        assert_eq!(restored.frontmatter.title(), "Round trip");
        match &restored.frontmatter {
            JfmFrontmatter::Confluence(fm) => {
                assert_eq!(fm.space_key, "DEV");
                assert_eq!(fm.version, Some(3));
                assert_eq!(fm.parent_id.as_deref(), Some("88888"));
            }
            _ => panic!("Expected Confluence frontmatter"),
        }
    }

    // ── content_item_to_document tests ───────────────────────────────

    #[test]
    fn content_item_jira_to_document() {
        let item = ContentItem {
            id: "PROJ-42".to_string(),
            title: "A JIRA issue".to_string(),
            body_adf: Some(serde_json::json!({
                "version": 1,
                "type": "doc",
                "content": [{
                    "type": "paragraph",
                    "content": [{"type": "text", "text": "Content"}]
                }]
            })),
            metadata: ContentMetadata::Jira {
                status: Some("Open".to_string()),
                issue_type: Some("Bug".to_string()),
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: vec![],
                parent: Some("PROJ-40".to_string()),
            },
        };
        let doc = content_item_to_document(&item, "https://org.atlassian.net").unwrap();
        assert_eq!(doc.frontmatter.doc_type(), "jira");
        assert_eq!(doc.frontmatter.id(), "PROJ-42");
        assert!(doc.body.contains("Content"));
        // Issue #182: plain `jira read` and the resource go this way.
        assert!(doc.render().unwrap().contains("\nparent: PROJ-40\n"));
    }

    #[test]
    fn content_item_confluence_to_document() {
        let item = ContentItem {
            id: "12345".to_string(),
            title: "A Confluence page".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(5),
                parent_id: None,
                live_doc: false,
            },
        };
        let doc = content_item_to_document(&item, "https://org.atlassian.net").unwrap();
        assert_eq!(doc.frontmatter.doc_type(), "confluence");
        assert_eq!(doc.frontmatter.id(), "12345");
        assert_eq!(doc.frontmatter.title(), "A Confluence page");
    }

    fn blog_post_item() -> ContentItem {
        ContentItem {
            id: "777".to_string(),
            title: "Release notes".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::BlogPost,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(2),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    #[test]
    fn a_blog_posts_document_says_so_after_its_type() {
        let rendered = content_item_to_document(&blog_post_item(), "https://org.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        assert!(
            rendered.starts_with("---\ntype: confluence\ncontent_type: blogpost\n"),
            "{rendered}"
        );
        assert!(!rendered.contains("parent_id"), "{rendered}");

        let restored = JfmDocument::parse(&rendered).unwrap();
        assert!(matches!(
            restored.frontmatter,
            JfmFrontmatter::Confluence(fm)
                if fm.content_type == ConfluenceContentType::BlogPost && fm.page_id == "777"
        ));
    }

    #[test]
    fn a_pages_document_does_not_name_its_content_type() {
        let mut item = blog_post_item();
        item.metadata = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(2),
            parent_id: None,
            live_doc: false,
        };
        let rendered = content_item_to_document(&item, "https://org.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        assert!(!rendered.contains("content_type"), "{rendered}");
    }

    #[test]
    fn content_type_must_be_page_or_blogpost() {
        let page = "---\ntype: confluence\ncontent_type: page\ninstance: https://o.net\ntitle: T\nspace_key: ENG\n---\n";
        assert!(matches!(
            JfmDocument::parse(page).unwrap().frontmatter,
            JfmFrontmatter::Confluence(fm) if fm.content_type == ConfluenceContentType::Page
        ));
        assert!(JfmDocument::parse(
            &page.replace("content_type: page", "content_type: whiteboard")
        )
        .is_err());
    }

    fn confluence_frontmatter(yaml: &str) -> Result<ConfluenceFrontmatter> {
        use JfmFrontmatter::Confluence;
        let input = format!("---\ntype: confluence\n{yaml}---\n\nBody\n");
        let parsed = JfmDocument::parse(&input)?.frontmatter;
        let Confluence(fm) = parsed else { panic!() };
        Ok(fm)
    }

    #[test]
    fn confluence_instance_title_and_space_key_may_be_omitted() {
        let fm = confluence_frontmatter("").unwrap();
        assert_eq!(fm.instance, "");
        assert_eq!(fm.title, "");
        assert_eq!(fm.space_key, "");
        assert_eq!(fm.page_id, "");
        assert_eq!(fm.version, None);
        assert_eq!(fm.parent_id, None);
        assert_eq!(fm.content_type, ConfluenceContentType::Page);
    }

    #[test]
    fn confluence_ids_may_be_integers_or_strings() {
        for yaml in [
            "page_id: 12345\nparent_id: 67890\n",
            "page_id: '12345'\nparent_id: \"67890\"\n",
        ] {
            let fm = confluence_frontmatter(yaml).unwrap();
            assert_eq!(fm.page_id, "12345", "{yaml:?}");
            assert_eq!(fm.parent_id.as_deref(), Some("67890"), "{yaml:?}");
        }
    }

    #[test]
    fn a_null_confluence_id_is_no_id() {
        let fm = confluence_frontmatter("page_id:\nparent_id: ~\nversion:\n").unwrap();
        assert_eq!(fm.page_id, "");
        assert_eq!(fm.parent_id, None);
        assert_eq!(fm.version, None);
        assert_eq!(
            confluence_frontmatter("version: ''\n").unwrap().version,
            None
        );
    }

    #[test]
    fn the_id_and_version_visitors_take_what_other_formats_send() {
        // YAML sends a positive integer as unsigned and null as unit; other
        // deserializers send signed integers and none.
        use serde::de::value::Error;
        use serde::de::Visitor;
        assert_eq!(
            IdVisitor.visit_i64::<Error>(5).unwrap().as_deref(),
            Some("5")
        );
        assert!(IdVisitor.visit_i64::<Error>(-5).is_err());
        assert_eq!(IdVisitor.visit_none::<Error>().unwrap(), None);
        assert_eq!(VersionVisitor.visit_i64::<Error>(5).unwrap(), Some(5));
        assert_eq!(VersionVisitor.visit_none::<Error>().unwrap(), None);
    }

    #[test]
    fn a_blank_instance_title_or_space_key_is_empty() {
        let fm = confluence_frontmatter("instance:\ntitle:\nspace_key: ~\n").unwrap();
        assert_eq!(fm.instance, "");
        assert_eq!(fm.title, "");
        assert_eq!(fm.space_key, "");
        assert!(confluence_frontmatter("title: [a]\n").is_err());
    }

    #[test]
    fn a_confluence_title_or_space_key_reads_as_written() {
        // Issue #277: `title: 2024` failed with "invalid type: integer", and
        // a number or boolean must not read otherwise than it is written.
        for written in [
            "2024",
            "-7",
            "1.10",
            "0x10",
            "0o17",
            "0b10",
            "+1",
            "-0",
            "1e3",
            ".inf",
            "True",
            "false",
            "007",
            "'0x10'",
            "\"a\\tb\"",
        ] {
            let fm = confluence_frontmatter(&format!("title: {written}\nspace_key: {written}\n"))
                .unwrap();
            let wanted = match written {
                "'0x10'" => "0x10",
                "\"a\\tb\"" => "a\tb",
                plain => plain,
            };
            assert_eq!((fm.title.as_str(), fm.space_key.as_str()), (wanted, wanted));
        }
        assert!(confluence_frontmatter("space_key: {a: 1}\n").is_err());
    }

    #[test]
    fn keeping_the_written_text_leaves_an_empty_key_and_bad_yaml_alone() {
        let mut fm = ConfluenceFrontmatter {
            title: String::new(),
            space_key: "16".to_string(),
            ..ConfluenceFrontmatter::default()
        };
        fm.keep_text_as_written("title: ~\nspace_key: [1]\n");
        assert_eq!((fm.title.as_str(), fm.space_key.as_str()), ("", "16"));
        fm.keep_text_as_written("space_key: {a: 1}\n");
        assert_eq!(fm.space_key, "16");
        fm.keep_text_as_written("space_key: [");
        assert_eq!(fm.space_key, "16");
        fm.keep_text_as_written("space_key: 0x10\n");
        assert_eq!(fm.space_key, "0x10");
    }

    /// The frontmatter of a JIRA document with `yaml` after its `type`, or
    /// of a document of `type: {doc_type}`.
    fn typed_frontmatter(doc_type: &str, yaml: &str) -> Result<JiraFrontmatter> {
        let input =
            format!("---\ntype: {doc_type}\ninstance: https://a.example.net\n{yaml}---\n\nB\n");
        match JfmDocument::parse(&input)?.frontmatter {
            JfmFrontmatter::Jira(fm) => Ok(fm),
            other => anyhow::bail!("a {} document", other.doc_type()),
        }
    }

    /// The frontmatter of a JIRA document with `yaml` after its `type`.
    fn jira_frontmatter(yaml: &str) -> Result<JiraFrontmatter> {
        typed_frontmatter("jira", yaml)
    }

    #[test]
    fn a_jira_summary_reads_as_written() {
        // Issue #291: `summary: 2024` failed with "invalid type: integer", and
        // a number or boolean must not read otherwise than it is written.
        for (written, wanted) in [
            ("2024", "2024"),
            ("1.10", "1.10"),
            ("0x10", "0x10"),
            ("0o17", "0o17"),
            ("+1", "+1"),
            ("-0", "-0"),
            ("1e3", "1e3"),
            ("True", "True"),
            ("007", "007"),
            ("'0x10'", "0x10"),
            ("\"a\\tb\"", "a\tb"),
            ("Fix login", "Fix login"),
            ("~", ""),
        ] {
            let fm = jira_frontmatter(&format!("summary: {written}\n")).unwrap();
            assert_eq!(fm.summary, wanted, "{written:?}");
        }
        // The summary is still required, and still text.
        for yaml in ["", "summary: [1]\n"] {
            assert!(jira_frontmatter(yaml).is_err(), "{yaml:?}");
        }
        // A Confluence document has no summary to keep.
        let err = typed_frontmatter("confluence", "title: 0x10\n").unwrap_err();
        assert_eq!(err.to_string(), "a confluence document");
    }

    #[test]
    fn keeping_the_written_summary_leaves_an_empty_one_and_bad_yaml_alone() {
        let mut fm = jira_frontmatter("summary: ''\n").unwrap();
        fm.keep_text_as_written("summary: 0x10\n");
        assert_eq!(fm.summary, "");
        fm.summary = "16".to_string();
        fm.keep_text_as_written("summary: [");
        assert_eq!(fm.summary, "16");

        let mut create = JiraCreateFrontmatter::default();
        create.keep_text_as_written("summary: 0x10\n");
        assert_eq!(create.summary, None);
        create.summary = Some(String::new());
        create.keep_text_as_written("summary: 0x10\n");
        assert_eq!(create.summary.as_deref(), Some(""));
        create.summary = Some("16".to_string());
        create.keep_text_as_written("summary: [");
        assert_eq!(create.summary.as_deref(), Some("16"));
        create.keep_text_as_written("summary: 0x10\n");
        assert_eq!(create.summary.as_deref(), Some("0x10"));
    }

    #[test]
    fn jira_text_fields_and_labels_read_as_written() {
        // Issue #299: these failed with "invalid type: integer", and a number
        // or boolean must not read otherwise than it is written.
        let fields = [
            "key",
            "project",
            "status",
            "issue_type",
            "parent",
            "assignee",
            "assignee_account_id",
            "reporter",
            "reporter_account_id",
            "priority",
        ];
        for (written, wanted) in [
            ("2024", "2024"),
            ("1.10", "1.10"),
            ("0x10", "0x10"),
            ("+1", "+1"),
            ("True", "True"),
            ("'0x10'", "0x10"),
            ("Task", "Task"),
        ] {
            let yaml = fields.map(|field| format!("{field}: {written}\n")).concat();
            let fm =
                jira_frontmatter(&format!("summary: S\n{yaml}labels: [{written}, 7]\n")).unwrap();
            let read = [
                Some(fm.key.as_str()),
                fm.project.as_deref(),
                fm.status.as_deref(),
                fm.issue_type.as_deref(),
                fm.parent.as_deref(),
                fm.assignee.as_deref(),
                fm.assignee_account_id.as_deref(),
                fm.reporter.as_deref(),
                fm.reporter_account_id.as_deref(),
                fm.priority.as_deref(),
            ];
            assert_eq!(read, [Some(wanted); 10], "{written:?}");
            assert_eq!(fm.labels, [wanted, "7"], "{written:?}");
        }
        // The acceptance criteria of the issue, as such.
        let fm = jira_frontmatter(
            "summary: S\nlabels: [2024, 0x10]\nissue_type: 10001\npriority: 1\nassignee: 2024\n",
        )
        .unwrap();
        assert_eq!(fm.labels, ["2024", "0x10"]);
        assert_eq!(fm.issue_type.as_deref(), Some("10001"));
        assert_eq!(fm.priority.as_deref(), Some("1"));
        assert_eq!(fm.assignee.as_deref(), Some("2024"));
        // A null is none (and an empty key, or an empty label, which the
        // label check refuses); a list or a map is still refused, naming the
        // field.
        let fm = jira_frontmatter("summary: S\nkey: ~\npriority: ~\nlabels: [~]\n").unwrap();
        assert_eq!((fm.key.as_str(), fm.priority), ("", None));
        assert_eq!(fm.labels, [""]);
        for (yaml, expected) in [
            ("priority: [1]\n", "a priority, as text"),
            ("issue_type: {a: 1}\n", "an issue_type, as text"),
            ("labels: [[1]]\n", "a label, as text"),
            ("key: [1]\n", "a key, as text"),
        ] {
            let err = jira_frontmatter(&format!("summary: S\n{yaml}")).unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{yaml:?}: {err:#}");
        }
    }

    #[test]
    fn keeping_the_written_text_leaves_empty_jira_fields_alone() {
        let yaml =
            "key: 0x10\nsummary: 0x10\nproject: 0x10\npriority: 0x10\nlabels: [0x10, 0x10]\n";
        let mut fm = jira_frontmatter("summary: S\n").unwrap();
        fm.summary = "16".to_string();
        fm.project = Some("16".to_string());
        fm.labels = vec![String::new(), "16".to_string()];
        fm.keep_text_as_written(yaml);
        assert_eq!(fm.key, "");
        assert_eq!(fm.summary, "0x10");
        assert_eq!(fm.project.as_deref(), Some("0x10"));
        assert_eq!(fm.priority, None);
        assert_eq!(fm.labels, ["", "0x10"]);

        let mut create = JiraCreateFrontmatter {
            key: "16".to_string(),
            priority: Some("16".to_string()),
            labels: vec!["16".to_string()],
            ..JiraCreateFrontmatter::default()
        };
        create.keep_text_as_written("priority: [");
        assert_eq!(create.priority.as_deref(), Some("16"));
        create.keep_text_as_written(yaml);
        assert_eq!(create.key, "0x10");
        assert_eq!(create.summary, None);
        assert_eq!(create.priority.as_deref(), Some("0x10"));
        assert_eq!(create.labels, ["0x10"]);
    }

    #[test]
    fn custom_field_numbers_and_booleans_read_as_written() {
        // Issue #593: these read as 16, 15, 3, 5, 0, -16 and booleans.
        let yaml = "custom_fields:\n  \
            Hex: &hex 0x10\n  \
            Again: *hex\n  \
            List: [0o17, 0b11, +5, -0, -0x10, True, TRUE, False, !!int 0x1F]\n  \
            Map: {name: True, id: 0x10, deeper: [{key: +5}]}\n  \
            Plain: [16, -5, true, false, '0x10', 007, 2.50, ~, text]\n  \
            Doc: {type: doc, version: +1, content: []}\n";
        let expected: BTreeMap<String, serde_norway::Value> = serde_norway::from_str(
            "Hex: '0x10'\n\
             Again: '0x10'\n\
             List: ['0o17', '0b11', '+5', '-0', '-0x10', 'True', 'TRUE', 'False', '0x1F']\n\
             Map: {name: 'True', id: '0x10', deeper: [{key: '+5'}]}\n\
             Plain: [16, -5, true, false, '0x10', '007', 2.5, ~, text]\n\
             Doc: {type: doc, version: 1, content: []}\n",
        )
        .unwrap();

        let written = jira_frontmatter(&format!("summary: S\n{yaml}")).unwrap();
        assert_eq!(written.custom_fields, expected);

        let mut create: JiraCreateFrontmatter = serde_norway::from_str(yaml).unwrap();
        create.keep_text_as_written(yaml);
        assert_eq!(create.custom_fields, expected);

        // What a read writes is quoted where it would read otherwise, so it
        // is left as it was.
        let held: BTreeMap<String, serde_norway::Value> = ["0x10", "+5", "True", "-0", "16"]
            .iter()
            .map(|text| ((*text).to_string(), (*text).into()))
            .collect();
        let yaml = serde_norway::to_string(&BTreeMap::from([("custom_fields", &held)])).unwrap();
        let mut read = jira_frontmatter(&format!("summary: S\n{yaml}")).unwrap();
        assert_eq!(read.custom_fields, held, "{yaml}");
        // Text that does not parse changes nothing.
        read.keep_text_as_written("custom_fields: [");
        assert_eq!(read.custom_fields, held);
    }

    #[test]
    fn the_text_visitor_takes_what_other_formats_send() {
        use serde::de::value::Error;
        use serde::de::Visitor;
        let visitor = || TextVisitor { key: "title" };
        assert_eq!(
            visitor().visit_i64::<Error>(-5).unwrap().as_deref(),
            Some("-5")
        );
        assert_eq!(visitor().visit_none::<Error>().unwrap(), None);
        assert_eq!(WrittenVisitor.visit_unit::<Error>().unwrap(), None);
    }

    #[test]
    fn a_confluence_id_must_be_a_string_or_a_whole_number() {
        for yaml in [
            "page_id: -5\n",
            "parent_id: 1.5\n",
            "page_id: [1]\n",
            "parent_id: true\n",
        ] {
            let err = confluence_frontmatter(yaml).unwrap_err();
            assert!(
                format!("{err:#}").contains("an ID, as a string or a non-negative integer"),
                "{yaml:?}: {err:#}"
            );
        }
    }

    #[test]
    fn a_confluence_version_may_be_a_numeric_string() {
        for yaml in ["version: 14\n", "version: '14'\n", "version: \" 14 \"\n"] {
            assert_eq!(confluence_frontmatter(yaml).unwrap().version, Some(14));
        }
        for yaml in [
            "version: 'fourteen'\n",
            "version: -1\n",
            "version: 4294967296\n",
            "version: 1.5\n",
        ] {
            let err = confluence_frontmatter(yaml).unwrap_err();
            assert!(
                format!("{err:#}").contains("a version number"),
                "{yaml:?}: {err:#}"
            );
        }
    }

    #[test]
    fn a_read_document_renders_as_before() {
        // Lenient parsing changes nothing in what `read` writes: IDs stay
        // quoted strings, the version a number.
        let doc = JfmDocument {
            frontmatter: JfmFrontmatter::Confluence(ConfluenceFrontmatter {
                content_type: ConfluenceContentType::Page,
                instance: "https://org.atlassian.net".to_string(),
                page_id: "12345".to_string(),
                title: "T".to_string(),
                space_key: "ENG".to_string(),
                status: None,
                version: Some(3),
                parent_id: Some("678".to_string()),
                digest: None,
                comment_markers: None,
            }),
            body: String::new(),
        };
        assert_eq!(
            doc.render().unwrap(),
            "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '12345'\n\
             title: T\nspace_key: ENG\nversion: 3\nparent_id: '678'\n---\n"
        );
    }
}
