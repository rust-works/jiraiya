//! Section reads of Confluence pages/blog posts and Jira descriptions, fields
//! and comments.
//!
//! Covers section view rendering and parsing (rust-works/jiraiya#533,
//! rust-works/jiraiya#534), and refuses a section read wherever a whole body is
//! expected.
//!
//! A section read holds a heading and its body, not the rest of the document.
//! Written back as a whole body, it would delete everything else. So it is
//! marked twice, as a rendered view is (see
//! [`crate::atlassian::confluence_rendered`]): in its frontmatter
//! (`type: confluence-section` or `type: jira-section`) and by a comment line
//! above the heading, and either has it refused as a body. Only a section edit
//! takes it, as the new content of the section it was read from (see
//! [`crate::atlassian::content_patch::parse_fragment`]).
//!
//! A page or blog post has a version, which the frontmatter gives, so that an
//! edit with the read can be refused once the page has moved on. A Jira
//! description has none, so its section read gives a digest of the section's
//! body instead (rust-works/jiraiya#698). So does the read of a section of a
//! live doc, which can be edited without a new version
//! (rust-works/jiraiya#736).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_compare::{content_digest, held_digest};
use crate::atlassian::adf_patch::{read_section, ReadAt, Section, SectionSelector};
use crate::atlassian::api::{ContentItem, ContentMetadata};
use crate::atlassian::confluence_rendered::refuse_rendered;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::convert::adf_to_markdown;
use crate::atlassian::document::{
    deserialize_id, deserialize_optional_id, deserialize_version, frontmatter_declares_type,
    split_delimited, strip_bom,
};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::fence::{classify_lines, FenceLine};

/// The `type` in the frontmatter of a section of a page or blog post.
pub const CONFLUENCE_SECTION_TYPE: &str = "confluence-section";

/// The `type` in the frontmatter of a section of a Jira issue's description.
pub const JIRA_SECTION_TYPE: &str = "jira-section";

/// How the marker line of a section read starts. A line of a body outside its
/// code blocks that starts so makes it a section read. JFM written from ADF
/// escapes a line of text that starts so.
pub(crate) const MARKER_START: &str = "<!-- jiraiya:section-only";

/// The marker line of a section read.
const MARKER_LINE: &str = "<!-- jiraiya:section-only: one section, not the whole body. Writing \
                           it as the body is refused. Put it back with a section patch of this \
                           heading. -->";

/// Why a section read is refused as a body.
const REFUSAL: &str = "this is a read of one section, not a whole body: writing it would delete \
                       everything else. It is accepted only as the new content of a section \
                       edit of the same heading (`patch --section`; MCP: a `*_patch` tool). To \
                       write the whole body, read it without `--section` (MCP: without \
                       `section`) and edit that document";

/// Which rich-text body of a Jira issue a section read or edit targets.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum JiraSectionTarget {
    /// The issue's `description`.
    #[default]
    Description,
    /// A rich-text field on the issue, by its canonical field ID (e.g.
    /// `customfield_10088`, `environment`) and optional display name.
    Field {
        /// Canonical Jira field ID.
        id: String,
        /// Human-readable field name, when known (omitted from section-read
        /// frontmatter, where the stable ID alone identifies the field).
        name: Option<String>,
    },
    /// A comment on the issue, by its comment ID.
    Comment {
        /// Comment ID.
        comment_id: String,
    },
}

impl JiraSectionTarget {
    /// Whether `self` and `other` name the same sub-resource of an issue,
    /// comparing fields by their canonical ID regardless of display name.
    #[must_use]
    pub fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Description, Self::Description) => true,
            (Self::Field { id: a, .. }, Self::Field { id: b, .. })
            | (Self::Comment { comment_id: a }, Self::Comment { comment_id: b }) => a == b,
            _ => false,
        }
    }

    fn field_label(id: &str, name: Option<&str>) -> String {
        name.map_or_else(
            || format!("field {id}"),
            |name| format!("field '{name}' ({id})"),
        )
    }

    /// Names the target within `issue_key` for body-parse and stale-read errors
    /// (`PROJ-1`, `field 'Acceptance Criteria' (customfield_10088) on PROJ-1`,
    /// `comment 10010 on PROJ-1`).
    pub(crate) fn subject_of(&self, issue_key: &str) -> String {
        match self {
            Self::Description => issue_key.to_string(),
            Self::Field { id, name } => {
                format!("{} on {issue_key}", Self::field_label(id, name.as_deref()))
            }
            Self::Comment { comment_id } => format!("comment {comment_id} on {issue_key}"),
        }
    }

    /// Names the target for CLI plan headings and update confirmations (`issue
    /// PROJ-1`, `field 'Acceptance Criteria' (customfield_10088) on issue
    /// PROJ-1`, `comment 10010 on PROJ-1`).
    pub(crate) fn cli_subject(&self, issue_key: &str) -> String {
        match self {
            Self::Description => format!("issue {issue_key}"),
            Self::Field { id, name } => format!(
                "{} on issue {issue_key}",
                Self::field_label(id, name.as_deref())
            ),
            Self::Comment { comment_id } => format!("comment {comment_id} on {issue_key}"),
        }
    }

    /// Names what an unchanged edit leaves as it is (`the description of issue
    /// PROJ-1`, `field 'Acceptance Criteria' (customfield_10088) of issue
    /// PROJ-1`, `the body of comment 10010 on PROJ-1`).
    pub(crate) fn unchanged_subject(&self, issue_key: &str) -> String {
        match self {
            Self::Description => format!("the description of issue {issue_key}"),
            Self::Field { id, name } => format!(
                "{} of issue {issue_key}",
                Self::field_label(id, name.as_deref())
            ),
            Self::Comment { comment_id } => {
                format!("the body of comment {comment_id} on {issue_key}")
            }
        }
    }

    /// Names what changed concurrently before `send_patch` (`The description of
    /// PROJ-1`, `Field 'Acceptance Criteria' (customfield_10088) of PROJ-1`,
    /// `Comment 10010 on PROJ-1`).
    pub(crate) fn changed_while_editing(&self, issue_key: &str) -> String {
        match self {
            Self::Description => format!("The description of {issue_key}"),
            Self::Field { id, name } => name.as_deref().map_or_else(
                || format!("Field {id} of {issue_key}"),
                |name| format!("Field '{name}' ({id}) of {issue_key}"),
            ),
            Self::Comment { comment_id } => format!("Comment {comment_id} on {issue_key}"),
        }
    }

    /// Names the target in a cross-target section-read refusal (`issue PROJ-1`
    /// or `the description of issue PROJ-1`, `field ... of issue PROJ-1`,
    /// `comment 10010 on issue PROJ-1`).
    pub(crate) fn read_of_subject(&self, issue_key: &str, specify_description: bool) -> String {
        match self {
            Self::Description if specify_description => {
                format!("the description of issue {issue_key}")
            }
            Self::Description => format!("issue {issue_key}"),
            Self::Field { id, name } => format!(
                "{} of issue {issue_key}",
                Self::field_label(id, name.as_deref())
            ),
            Self::Comment { comment_id } => format!("comment {comment_id} on issue {issue_key}"),
        }
    }
}

/// Where a section read was taken from, as its frontmatter says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionSource {
    /// The page's or blog post's type; `None` for Jira content.
    pub content_type: Option<ConfluenceContentType>,
    /// Which rich-text body of a Jira issue the section came from.
    pub jira_target: JiraSectionTarget,
    /// The site's URL. Empty when the frontmatter does not say.
    pub instance: String,
    /// The page or blog post ID, or the issue key. Empty when the frontmatter
    /// does not say.
    pub id: String,
    /// The version of the page or blog post read.
    pub version: Option<u32>,
    /// Which heading was read. `None` when the frontmatter does not say.
    pub at: Option<ReadAt>,
    /// The digest of the body of a Jira section, or a live doc's, as read: of
    /// the blocks below its heading. `None` when the frontmatter does not say.
    pub digest: Option<String>,
}

/// Content that is a section read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SectionRead {
    /// Marked by its marker line alone, without the frontmatter.
    Marked,
    /// With the frontmatter, which says where it is from.
    From(SectionSource),
}

/// The frontmatter of a section read.
#[derive(Serialize)]
struct ViewFrontmatter<'a> {
    r#type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<ConfluenceContentType>,
    instance: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    comment_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    section: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurrence: Option<usize>,
    /// With `occurrence`, how many headings `section` matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    occurrences: Option<usize>,
    /// The section's [`section_digest`], for a Jira issue or a live doc.
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<&'a str>,
}

/// What is read back from the frontmatter of a section read.
#[derive(Deserialize)]
struct SourceFrontmatter {
    r#type: String,
    #[serde(default)]
    content_type: ConfluenceContentType,
    #[serde(default)]
    instance: Option<String>,
    #[serde(default, deserialize_with = "deserialize_id")]
    page_id: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    field: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    comment_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_version")]
    version: Option<u32>,
    #[serde(default)]
    section: Option<String>,
    #[serde(default)]
    occurrence: Option<usize>,
    #[serde(default)]
    occurrences: Option<usize>,
    #[serde(default)]
    digest: Option<String>,
}

/// A digest of the body of `section`: the blocks below its heading, which a
/// replace of it discards. The heading, which a replace keeps, is left out.
///
/// What carries no content is set aside (see
/// [`crate::atlassian::adf_compare`]).
///
/// # Errors
///
/// Fails when the blocks cannot be serialized.
fn body_digest(section: &Section) -> Result<String> {
    content_digest(section.blocks.get(1..).unwrap_or_default())
        .context("Failed to serialize the section's blocks")
}

/// The digest of the body of `section` of `item` that a section read gives and
/// is later held to: [`body_digest`] for a Jira issue. A page or blog post is
/// compared as a live doc is ([`held_digest`]), so that what its editor
/// changes by itself, and the highlight of an inline comment, are set aside.
///
/// # Errors
///
/// Fails when the blocks cannot be serialized.
pub(crate) fn section_digest(item: &ContentItem, section: &Section) -> Result<String> {
    if matches!(item.metadata, ContentMetadata::Jira { .. }) {
        return body_digest(section);
    }
    let body = serde_json::to_value(AdfDocument {
        content: section.blocks.get(1..).unwrap_or_default().to_vec(),
        ..AdfDocument::new()
    })
    .context("Failed to serialize the section's blocks")?;
    Ok(held_digest(None, Some(&body), &item.id))
}

/// The section `selector` names of `item`, a page, blog post or issue as just
/// read, as a section read: frontmatter saying where it is from, the marker
/// line, and the JFM of the heading and its body.
///
/// The section is the one an edit with the same selector changes (see
/// [`read_section`]).
///
/// # Errors
///
/// Fails when no heading matches, or more than one, and when the body cannot
/// be rendered.
pub fn section_document(
    item: &ContentItem,
    instance_url: &str,
    selector: &SectionSelector,
) -> Result<String> {
    section_document_for(
        item,
        instance_url,
        selector,
        &JiraSectionTarget::Description,
    )
}

/// As [`section_document`], recording `jira_target` (`field` or `comment_id`)
/// when `item` is Jira content other than an issue's description.
///
/// # Errors
///
/// Fails when no heading matches, or more than one, and when the body cannot
/// be rendered.
pub fn section_document_for(
    item: &ContentItem,
    instance_url: &str,
    selector: &SectionSelector,
    jira_target: &JiraSectionTarget,
) -> Result<String> {
    let subject = match &item.metadata {
        ContentMetadata::Jira { .. } => jira_target.subject_of(&item.id),
        ContentMetadata::Confluence { .. } => item.id.clone(),
    };
    let body = match &item.body_adf {
        Some(value) if !value.is_null() => serde_json::from_value(value.clone())
            .with_context(|| format!("Failed to parse the current body of {subject}"))?,
        _ => AdfDocument::new(),
    };
    let section = read_section(&body, selector)?;
    let held = matches!(item.metadata, ContentMetadata::Jira { .. }) || item.is_held_by_digest();
    let digest = if held {
        Some(section_digest(item, &section)?)
    } else {
        None
    };
    let markdown = adf_to_markdown(&AdfDocument {
        content: section.blocks,
        ..AdfDocument::new()
    })?;

    let id = Some(item.id.as_str());
    let (kind, content_type, page_id, key, field, comment_id, version) = match &item.metadata {
        ContentMetadata::Confluence {
            content_type,
            version,
            ..
        } => (
            CONFLUENCE_SECTION_TYPE,
            Some(*content_type).filter(|content_type| !content_type.is_page()),
            id,
            None,
            None,
            None,
            *version,
        ),
        ContentMetadata::Jira { .. } => {
            let (field, comment_id) = match jira_target {
                JiraSectionTarget::Description => (None, None),
                JiraSectionTarget::Field { id: field_id, .. } => (Some(field_id.as_str()), None),
                JiraSectionTarget::Comment { comment_id } => (None, Some(comment_id.as_str())),
            };
            (JIRA_SECTION_TYPE, None, None, id, field, comment_id, None)
        }
    };
    let frontmatter = serde_norway::to_string(&ViewFrontmatter {
        r#type: kind,
        content_type,
        instance: instance_url,
        page_id,
        key,
        field,
        comment_id,
        version,
        section: &section.heading,
        occurrence: section.occurrence,
        occurrences: section.occurrence.map(|_| section.matching),
        digest: digest.as_deref(),
    })
    .context("Failed to serialize the section's frontmatter to YAML")?;
    let end = if markdown.ends_with('\n') { "" } else { "\n" };
    Ok(format!(
        "---\n{frontmatter}---\n\n{MARKER_LINE}\n\n{markdown}{end}"
    ))
}

/// The index of the first line of `input` that is a section read's marker.
fn marker_line(input: &str) -> Option<usize> {
    if !input.contains(MARKER_START) {
        return None;
    }
    let lines: Vec<&str> = strip_bom(input).lines().collect();
    lines
        .iter()
        .zip(classify_lines(&lines))
        .position(|(line, kind)| {
            kind == FenceLine::Text && line.trim_start().starts_with(MARKER_START)
        })
}

/// Whether `input` has the frontmatter of a section read.
fn declares_section(input: &str) -> bool {
    [CONFLUENCE_SECTION_TYPE, JIRA_SECTION_TYPE]
        .iter()
        .any(|kind| frontmatter_declares_type(input, kind))
}

/// Whether `input` is a section read, whole or without its frontmatter.
pub(crate) fn is_section_view(input: &str) -> bool {
    declares_section(input) || marker_line(input).is_some()
}

/// Refuses a read that is not the source of a whole body as input: a rendered
/// view, or a read of one section.
///
/// # Errors
///
/// Fails when `input` is either.
pub(crate) fn refuse_view(input: &str) -> Result<()> {
    refuse_rendered(input)?;
    if is_section_view(input) {
        return Err(AtlassianError::InvalidDocument(REFUSAL.to_string()).into());
    }
    Ok(())
}

/// How much of `input`, the new content of a section edit, is the frontmatter
/// of a section read, which names no image of the content. `0` for any other
/// input.
///
/// # Errors
///
/// Fails when the frontmatter of a section read is unterminated.
pub(crate) fn section_frontmatter_len(input: &str) -> Result<usize> {
    if !declares_section(input) {
        return Ok(0);
    }
    let (_, body) = split_delimited(input)?;
    Ok(input.len() - body.len())
}

/// What a section edit takes from `input` when it is a section read: its
/// markdown without the frontmatter and the marker line, and what the
/// frontmatter says, if it has one. `None` for any other input.
///
/// # Errors
///
/// Fails when the frontmatter of a section read is unterminated or cannot be
/// read.
pub(crate) fn take_section_view(input: &str) -> Result<Option<(String, SectionRead)>> {
    if !is_section_view(input) {
        return Ok(None);
    }
    let (read, body) = if declares_section(input) {
        let (yaml, body) = split_delimited(input)?;
        let source = yaml.map(parse_source).transpose()?;
        (source.map_or(SectionRead::Marked, SectionRead::From), body)
    } else {
        (SectionRead::Marked, strip_bom(input).to_string())
    };
    let marker = marker_line(&body);
    let markdown = body
        .split_inclusive('\n')
        .enumerate()
        .filter(|(n, _)| Some(*n) != marker)
        .map(|(_, line)| line)
        .collect();
    Ok(Some((markdown, read)))
}

/// Reads where a section read is from out of its frontmatter.
fn parse_source(yaml: &str) -> Result<SectionSource> {
    let frontmatter: SourceFrontmatter =
        serde_norway::from_str(yaml).context("Failed to parse the section read's frontmatter")?;
    let jira = frontmatter.r#type == JIRA_SECTION_TYPE;
    let non_empty = |value: Option<String>| {
        value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let jira_target = if jira {
        match (
            non_empty(frontmatter.field),
            non_empty(frontmatter.comment_id),
        ) {
            (Some(_), Some(_)) => {
                bail!("A Jira section read's frontmatter cannot name both `field` and `comment_id`")
            }
            (Some(id), None) => JiraSectionTarget::Field { id, name: None },
            (None, Some(comment_id)) => JiraSectionTarget::Comment { comment_id },
            (None, None) => JiraSectionTarget::Description,
        }
    } else {
        JiraSectionTarget::Description
    };
    Ok(SectionSource {
        content_type: (!jira).then_some(frontmatter.content_type),
        jira_target,
        instance: frontmatter.instance.unwrap_or_default().trim().to_string(),
        id: if jira {
            frontmatter.key.unwrap_or_default()
        } else {
            frontmatter.page_id
        },
        version: frontmatter.version,
        digest: non_empty(frontmatter.digest),
        // A line with no `occurrence` matched one heading.
        at: frontmatter.section.and_then(|heading| {
            let occurrence = frontmatter.occurrence;
            let matching = match occurrence {
                Some(_) => frontmatter.occurrences?,
                None => 1,
            };
            Some(ReadAt {
                heading,
                occurrence,
                matching,
            })
        }),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf::AdfNode;
    use crate::atlassian::adf_validated::{body_to_validated_adf, markdown_to_validated_adf};
    use crate::atlassian::confluence_write::PageContent;
    use crate::atlassian::content_patch::{parse_fragment, PatchProduct};
    use crate::atlassian::convert::markdown_to_adf;
    use crate::atlassian::create::{resolve_confluence_create, resolve_jira_create};
    use crate::atlassian::document::{markdown_body, JfmDocument};
    use crate::atlassian::jira_write::JiraDocument;
    use crate::test_support::sectioned_body;

    const SITE: &str = "https://example.atlassian.net";

    fn page(content_type: ConfluenceContentType, body: Option<serde_json::Value>) -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: "Plan".to_string(),
            body_adf: body,
            metadata: ContentMetadata::Confluence {
                content_type,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(3),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    fn issue(body: Option<serde_json::Value>) -> ContentItem {
        ContentItem {
            id: "PROJ-1".to_string(),
            title: "S".to_string(),
            body_adf: body,
            metadata: ContentMetadata::Jira {
                status: None,
                issue_type: None,
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: Vec::new(),
                parent: None,
            },
        }
    }

    fn install() -> SectionSelector {
        SectionSelector {
            heading: "Install".to_string(),
            level: None,
            occurrence: None,
        }
    }

    fn view() -> String {
        section_document(
            &page(ConfluenceContentType::Page, Some(sectioned_body())),
            SITE,
            &install(),
        )
        .unwrap()
    }

    #[test]
    fn a_page_section_says_where_it_is_from_and_holds_only_the_section() {
        assert_eq!(
            view(),
            format!(
                "---\ntype: confluence-section\ninstance: {SITE}\npage_id: '12345'\nversion: 3\n\
                 section: '## Install'\n---\n\n{MARKER_LINE}\n\n## Install\n\nRun it.\n"
            )
        );
    }

    #[test]
    fn blog_post_and_issue_sections_say_what_they_are() {
        let post = section_document(
            &page(ConfluenceContentType::BlogPost, Some(sectioned_body())),
            SITE,
            &install(),
        )
        .unwrap();
        assert!(
            post.starts_with("---\ntype: confluence-section\ncontent_type: blogpost\n"),
            "{post}"
        );
        let description =
            section_document(&issue(Some(sectioned_body())), SITE, &install()).unwrap();
        // The digest is of the body alone, not of the heading.
        let body: Vec<AdfNode> =
            serde_json::from_value(serde_json::json!([sectioned_body()["content"][1]])).unwrap();
        let digest = content_digest(&body).unwrap();
        assert_eq!(
            description,
            format!(
                "---\ntype: jira-section\ninstance: {SITE}\nkey: PROJ-1\n\
                 section: '## Install'\ndigest: {digest}\n---\n\n{MARKER_LINE}\n\n## Install\n\n\
                 Run it.\n"
            )
        );
        let read = take_section_view(&description).unwrap().unwrap().1;
        assert!(
            matches!(&read, SectionRead::From(source) if source.digest.as_ref() == Some(&digest)),
            "{read:?}"
        );
    }

    #[test]
    fn one_of_equal_headings_is_numbered() {
        let mut body = sectioned_body();
        body["content"][2]["content"][0]["text"] = serde_json::json!("Install");
        let second = section_document(
            &page(ConfluenceContentType::Page, Some(body)),
            SITE,
            &SectionSelector {
                occurrence: Some(2),
                ..install()
            },
        )
        .unwrap();
        assert!(
            second.contains("section: '## Install'\noccurrence: 2\noccurrences: 2\n---\n"),
            "{second}"
        );
        assert!(second.ends_with("## Install\n\nCall it.\n"), "{second}");
    }

    #[test]
    fn an_empty_or_unreadable_body_has_no_section() {
        for body in [None, Some(serde_json::Value::Null)] {
            let err = section_document(&issue(body), SITE, &install())
                .unwrap_err()
                .to_string();
            assert!(err.contains("the document has no headings"), "{err}");
        }
        let err = section_document(&issue(Some(serde_json::json!(7))), SITE, &install())
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Failed to parse the current body of PROJ-1");
    }

    /// The whole section read, and each of what a caller may cut it down to.
    fn inputs() -> Vec<String> {
        let document = view();
        let (_, body) = document.split_once("\n---\n").unwrap();
        let (frontmatter, rest) = document.split_once(MARKER_START).unwrap();
        let (_, markdown) = rest.split_once('\n').unwrap();
        vec![
            document.clone(),
            document.replace('\n', "\r\n"),
            format!("\u{feff}{document}"),
            // Without the frontmatter, or without the marker.
            body.to_string(),
            format!("{frontmatter}{markdown}"),
            "---\ntype: \"jira-section\" # mine\n---\ntext\n".to_string(),
            // Text put before the marker, and the marker indented or alone.
            format!("# Mine\n\n{body}"),
            "  <!-- jiraiya:section-only -->".to_string(),
        ]
    }

    #[track_caller]
    fn assert_refused<T: std::fmt::Debug>(result: Result<T>, input: &str) {
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("a read of one section, not a whole body"),
            "{error}\n{input}"
        );
    }

    #[test]
    fn every_place_a_whole_body_is_read_refuses_a_section() {
        for input in inputs() {
            let i = input.as_str();
            assert!(is_section_view(i), "{i}");
            assert_refused(refuse_view(i), i);
            assert_refused(markdown_to_adf(i), i);
            assert_refused(markdown_to_validated_adf(i), i);
            assert_refused(body_to_validated_adf(i), i);
            assert_refused(PageContent::from_markdown(i), i);
            assert_refused(AdfDocument::from_json_str(i), i);
            assert_refused(resolve_jira_create(i, None, None, None, Vec::new()), i);
        }
    }

    #[test]
    fn every_document_parse_refuses_a_section() {
        let document = view();
        let d = document.as_str();
        assert_refused(JfmDocument::parse(d), d);
        assert_refused(PageContent::from_document(d), d);
        assert_refused(markdown_body(d), d);
        assert_refused(JiraDocument::parse(d), d);
        assert_refused(
            resolve_confluence_create(ConfluenceContentType::Page, d, None, None, None),
            d,
        );
    }

    #[test]
    fn a_section_edit_takes_the_markdown_below_the_marker_and_its_source() {
        for input in [view(), view().replace('\n', "\r\n")] {
            let fragment = parse_fragment(&input, false, PatchProduct::Confluence).unwrap();
            assert_eq!(
                fragment.read,
                Some(SectionRead::From(SectionSource {
                    content_type: Some(ConfluenceContentType::Page),
                    jira_target: JiraSectionTarget::Description,
                    instance: SITE.to_string(),
                    id: "12345".to_string(),
                    version: Some(3),
                    at: Some(ReadAt {
                        heading: "## Install".to_string(),
                        occurrence: None,
                        matching: 1,
                    }),
                    digest: None,
                }))
            );
            let types: Vec<_> = fragment.content.iter().map(|n| &n.node_type).collect();
            assert_eq!(types, ["heading", "paragraph"], "{input:?}");
        }
        // Without the frontmatter, there is nothing to hold the edit to; and
        // without the marker, the frontmatter still says.
        let document = view();
        let (_, body) = document.split_once("\n---\n").unwrap();
        let fragment = parse_fragment(body, false, PatchProduct::Confluence).unwrap();
        assert_eq!(fragment.read, Some(SectionRead::Marked));
        assert_eq!(fragment.content.len(), 2);
        let unmarked = document.replace(MARKER_LINE, "");
        let fragment = parse_fragment(&unmarked, false, PatchProduct::Confluence).unwrap();
        assert_eq!(fragment.content.len(), 2);
        assert!(matches!(fragment.read, Some(SectionRead::From(_))));
    }

    #[test]
    fn a_jira_section_names_its_key_and_ids_may_be_written_as_numbers() {
        let read = |input: &str| take_section_view(input).unwrap().unwrap().1;
        // An `occurrence` without `occurrences` cannot be checked, and a blank
        // digest is none.
        assert_eq!(
            read(
                "---\ntype: jira-section\nkey: PROJ-1\ninstance:\nsection: S\noccurrence: 2\n\
                 digest: ' '\n---\n"
            ),
            SectionRead::From(SectionSource {
                content_type: None,
                jira_target: JiraSectionTarget::Description,
                instance: String::new(),
                id: "PROJ-1".to_string(),
                version: None,
                at: None,
                digest: None,
            })
        );
        assert_eq!(
            read(
                "---\ntype: confluence-section\ncontent_type: blogpost\npage_id: 12\n\
                 version: \"4\"\nsection: S\noccurrence: 2\noccurrences: 3\n---\n"
            ),
            SectionRead::From(SectionSource {
                content_type: Some(ConfluenceContentType::BlogPost),
                jira_target: JiraSectionTarget::Description,
                instance: String::new(),
                id: "12".to_string(),
                version: Some(4),
                at: Some(ReadAt {
                    heading: "S".to_string(),
                    occurrence: Some(2),
                    matching: 3,
                }),
                digest: None,
            })
        );
    }

    #[test]
    fn a_broken_section_frontmatter_is_an_error() {
        for input in [
            "---\ntype: jira-section\n",
            "---\ntype: jira-section\nversion: [1]\n---\n",
        ] {
            assert!(
                parse_fragment(input, false, PatchProduct::Jira).is_err(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn a_whole_document_is_still_refused_as_a_sections_content() {
        let input =
            format!("---\ntype: confluence\npage_id: '1'\n---\n\n{MARKER_LINE}\n\n## Install\n");
        let err = parse_fragment(&input, false, PatchProduct::Confluence)
            .unwrap_err()
            .to_string();
        assert!(err.contains("whole JFM document"), "{err}");
    }

    #[test]
    fn a_section_read_is_not_adf_content() {
        let view = view();
        assert_refused(parse_fragment(&view, true, PatchProduct::Confluence), &view);
    }

    #[test]
    fn a_source_document_is_not_taken_for_a_section() {
        for input in [
            "",
            "text",
            "---\ntype: confluence\npage_id: '1'\n---\n\nbody\n",
            "text\n\n---\n\ntype: jira-section\n",
            "```\n<!-- jiraiya:section-only -->\n```\n",
            "Text about <!-- jiraiya:section-only --> in a line",
            "`<!-- jiraiya:section-only -->`",
        ] {
            assert!(!is_section_view(input), "{input:?}");
            assert!(take_section_view(input).unwrap().is_none(), "{input:?}");
            markdown_to_adf(input).unwrap();
        }
    }

    /// A page whose own text is the marker reads and writes back as before.
    #[test]
    fn a_page_that_quotes_the_marker_round_trips() {
        let quoted = || AdfNode::text(MARKER_LINE);
        for node in [
            AdfNode::paragraph(vec![quoted()]),
            AdfNode::paragraph(vec![quoted(), AdfNode::hard_break(), quoted()]),
            AdfNode::bullet_list(vec![AdfNode::list_item(vec![
                AdfNode::paragraph(vec![quoted()]),
                AdfNode::paragraph(vec![quoted()]),
            ])]),
            AdfNode::code_block(None, MARKER_LINE),
        ] {
            let mut doc = AdfDocument::new();
            doc.content.push(node);
            let markdown = adf_to_markdown(&doc).unwrap();
            assert!(!is_section_view(&markdown), "{markdown}");
            assert_eq!(markdown_to_adf(&markdown).unwrap(), doc, "{markdown}");
        }
    }

    #[test]
    fn the_marker_line_is_one_the_detection_knows() {
        assert!(MARKER_LINE.starts_with(MARKER_START));
        assert!(!MARKER_LINE.contains('\n'));
    }

    #[test]
    fn jira_field_and_comment_sections_record_and_parse_their_target() {
        let field_target = JiraSectionTarget::Field {
            id: "customfield_10088".to_string(),
            name: Some("Acceptance Criteria".to_string()),
        };
        let field_view = section_document_for(
            &issue(Some(sectioned_body())),
            SITE,
            &install(),
            &field_target,
        )
        .unwrap();
        assert!(
            field_view.contains("key: PROJ-1\nfield: customfield_10088\nsection: '## Install'\n"),
            "{field_view}"
        );
        assert_refused(body_to_validated_adf(&field_view), &field_view);
        let (_, read) = take_section_view(&field_view).unwrap().unwrap();
        let SectionRead::From(source) = read else {
            panic!("expected From, got {read:?}");
        };
        assert_eq!(
            source.jira_target,
            JiraSectionTarget::Field {
                id: "customfield_10088".to_string(),
                name: None,
            }
        );
        assert!(source.jira_target.same_target(&field_target));
        assert!(!source
            .jira_target
            .same_target(&JiraSectionTarget::Description));

        let comment_target = JiraSectionTarget::Comment {
            comment_id: "10010".to_string(),
        };
        let comment_view = section_document_for(
            &issue(Some(sectioned_body())),
            SITE,
            &install(),
            &comment_target,
        )
        .unwrap();
        assert!(
            comment_view.contains("key: PROJ-1\ncomment_id: '10010'\nsection: '## Install'\n"),
            "{comment_view}"
        );
        assert_refused(body_to_validated_adf(&comment_view), &comment_view);
        let (_, read) = take_section_view(&comment_view).unwrap().unwrap();
        let SectionRead::From(source) = read else {
            panic!("expected From, got {read:?}");
        };
        assert_eq!(source.jira_target, comment_target);
        assert!(source.jira_target.same_target(&comment_target));
        assert!(!source.jira_target.same_target(&field_target));

        // An unquoted numeric `comment_id` in frontmatter parses as its string ID.
        let unquoted = "---\ntype: jira-section\nkey: PROJ-1\ncomment_id: 10010\nsection: S\n---\n";
        let (_, read) = take_section_view(unquoted).unwrap().unwrap();
        assert!(matches!(
            read,
            SectionRead::From(SectionSource {
                jira_target: JiraSectionTarget::Comment { comment_id },
                ..
            }) if comment_id == "10010"
        ));

        // Naming both `field` and `comment_id` in frontmatter is refused.
        let both =
            "---\ntype: jira-section\nkey: PROJ-1\nfield: customfield_1\ncomment_id: 10\n---\n";
        let err = take_section_view(both).unwrap_err().to_string();
        assert!(
            err.contains("cannot name both `field` and `comment_id`"),
            "{err}"
        );

        // Unreadable body errors name the field or comment.
        let bad_field = section_document_for(
            &issue(Some(serde_json::json!(7))),
            SITE,
            &install(),
            &field_target,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            bad_field,
            "Failed to parse the current body of field 'Acceptance Criteria' (customfield_10088) on PROJ-1"
        );
        let bad_comment = section_document_for(
            &issue(Some(serde_json::json!(7))),
            SITE,
            &install(),
            &comment_target,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            bad_comment,
            "Failed to parse the current body of comment 10010 on PROJ-1"
        );
    }

    #[test]
    fn jira_section_target_labels_each_kind_with_and_without_display_name() {
        let desc = JiraSectionTarget::Description;
        let named = JiraSectionTarget::Field {
            id: "customfield_1".to_string(),
            name: Some("Notes".to_string()),
        };
        let unnamed = JiraSectionTarget::Field {
            id: "customfield_1".to_string(),
            name: None,
        };
        let comment = JiraSectionTarget::Comment {
            comment_id: "42".to_string(),
        };

        assert_eq!(desc.subject_of("PROJ-1"), "PROJ-1");
        assert_eq!(
            named.subject_of("PROJ-1"),
            "field 'Notes' (customfield_1) on PROJ-1"
        );
        assert_eq!(
            unnamed.subject_of("PROJ-1"),
            "field customfield_1 on PROJ-1"
        );
        assert_eq!(comment.subject_of("PROJ-1"), "comment 42 on PROJ-1");

        assert_eq!(desc.cli_subject("PROJ-1"), "issue PROJ-1");
        assert_eq!(
            named.cli_subject("PROJ-1"),
            "field 'Notes' (customfield_1) on issue PROJ-1"
        );
        assert_eq!(
            unnamed.cli_subject("PROJ-1"),
            "field customfield_1 on issue PROJ-1"
        );
        assert_eq!(comment.cli_subject("PROJ-1"), "comment 42 on PROJ-1");

        assert_eq!(
            desc.unchanged_subject("PROJ-1"),
            "the description of issue PROJ-1"
        );
        assert_eq!(
            named.unchanged_subject("PROJ-1"),
            "field 'Notes' (customfield_1) of issue PROJ-1"
        );
        assert_eq!(
            unnamed.unchanged_subject("PROJ-1"),
            "field customfield_1 of issue PROJ-1"
        );
        assert_eq!(
            comment.unchanged_subject("PROJ-1"),
            "the body of comment 42 on PROJ-1"
        );

        assert_eq!(
            desc.changed_while_editing("PROJ-1"),
            "The description of PROJ-1"
        );
        assert_eq!(
            named.changed_while_editing("PROJ-1"),
            "Field 'Notes' (customfield_1) of PROJ-1"
        );
        assert_eq!(
            unnamed.changed_while_editing("PROJ-1"),
            "Field customfield_1 of PROJ-1"
        );
        assert_eq!(
            comment.changed_while_editing("PROJ-1"),
            "Comment 42 on PROJ-1"
        );

        assert_eq!(desc.read_of_subject("PROJ-1", false), "issue PROJ-1");
        assert_eq!(
            desc.read_of_subject("PROJ-1", true),
            "the description of issue PROJ-1"
        );
        assert_eq!(
            named.read_of_subject("PROJ-1", true),
            "field 'Notes' (customfield_1) of issue PROJ-1"
        );
        assert_eq!(
            unnamed.read_of_subject("PROJ-1", false),
            "field customfield_1 of issue PROJ-1"
        );
        assert_eq!(
            comment.read_of_subject("PROJ-1", false),
            "comment 42 on issue PROJ-1"
        );
    }
}
