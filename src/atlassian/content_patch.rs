//! Plans and sends an edit of one part of a Confluence page or blog post, or
//! of a Jira issue's description, rich-text field or comment
//! (rust-works/jiraiya#444, rust-works/jiraiya#534).
//!
//! The edit itself is made on the ADF the item has now, by [`apply_patch`],
//! so the rest of the body goes back as it came. `confluence patch`, `confluence blog patch`,
//! `jira patch`, `jira comment patch` and their MCP tools all go through
//! [`plan_patch`] and [`send_patch`].

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_compare;
use crate::atlassian::adf_patch::{
    apply_patch, jfm_diff, names_heading_read, read_section, starts_with_heading, PatchEdit,
};
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::comment_body::check_comment_body;
use crate::atlassian::confluence_links::{body_warnings, LinkWrite};
use crate::atlassian::confluence_media::{
    resolve_write_media, BodyWrite, OnUnknownMedia, RebuiltMedia,
};
use crate::atlassian::confluence_rendered::refuse_rendered;
use crate::atlassian::confluence_types::{ConfluenceContentType, PageStatus};
use crate::atlassian::confluence_write::{draft_message_warning, same_site, PageContent};
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::document::declares_jfm_frontmatter;
use crate::atlassian::editor_draft::{check_write_draft, OnEditorDraft};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::inline_comment::{check_write_anchors, OnDetach};
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::media_embed::{
    embed_body_over, has_embeddable_images, ApproveUploads, AttachmentStore, LeftAsIs,
};
use crate::atlassian::recheck::recheck_write_with_media;
use crate::atlassian::section_view::{
    section_digest, section_frontmatter_len, take_section_view, JiraSectionTarget, SectionRead,
    SectionSource,
};

/// The product whose content an edit is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchProduct {
    /// A Confluence page or blog post.
    Confluence,
    /// A Jira issue's description, rich-text field or comment.
    Jira,
}

/// The new content of a section edit.
#[derive(Debug, Clone, PartialEq)]
pub struct Fragment {
    /// The blocks.
    pub content: Vec<AdfNode>,
    /// Set when the input is a section read (see
    /// [`crate::atlassian::section_view`]). The edit is held to it by
    /// [`hold_to_read`].
    pub read: Option<SectionRead>,
}

/// Converts the new content of a section edit: JFM markdown without
/// frontmatter, a section read, or an ADF document whose blocks are the
/// content.
///
/// Content for Confluence is refused when it carries attributes Confluence
/// refuses, as a write's body is.
pub fn parse_fragment(input: &str, adf: bool, product: PatchProduct) -> Result<Fragment> {
    // A section read is the one view a section edit takes.
    let view = if adf { None } else { take_section_view(input)? };
    let (input, read) = match &view {
        Some((markdown, read)) => (markdown.as_str(), Some(read.clone())),
        None => (input, None),
    };
    refuse_rendered(input)?;
    if adf {
        let doc = match product {
            PatchProduct::Confluence => PageContent::from_adf_json(input)?.adf,
            PatchProduct::Jira => AdfDocument::from_json_str(input)?,
        };
        return Ok(Fragment {
            content: doc.content,
            read,
        });
    }
    // A whole document is the whole body, not a section's: refuse it rather
    // than drop its frontmatter as a comment does. Other input that opens with
    // `---` starts with a horizontal rule.
    if declares_jfm_frontmatter(input) {
        bail!(
            "The new content is a whole JFM document, with frontmatter, but a section edit takes \
             only the markdown of the section's body, or a read of the section. Use `write` to \
             replace the whole body"
        );
    }
    let doc = match product {
        PatchProduct::Confluence => PageContent::from_markdown(input)?.adf,
        PatchProduct::Jira => markdown_to_adf(input)?,
    };
    Ok(Fragment {
        content: doc.content,
        read,
    })
}

/// The new content of a JFM section edit, and how to embed its images.
#[derive(Clone, Copy)]
pub struct PatchImages<'a> {
    /// The content as it was given: JFM, or a section read.
    pub input: &'a str,
    /// The file it was read from, against whose directory a relative image
    /// path resolves.
    pub body_path: Option<&'a Path>,
    /// Upload the images a local path names, and embed them.
    pub upload_images: bool,
    /// Upload nothing.
    pub dry_run: bool,
    /// Asked before anything is uploaded, when set.
    pub approve_uploads: Option<ApproveUploads<'a>>,
}

impl PatchImages<'_> {
    /// Whether the content holds an image to embed, so that the attachments
    /// of the target are needed.
    #[must_use]
    pub fn wanted(&self) -> bool {
        has_embeddable_images(self.input, self.upload_images)
    }
}

/// What [`plan_patch`] is given once the images of a section edit are embedded.
#[derive(Debug)]
pub struct EmbeddedPatch {
    /// The content to edit: read again if images were uploaded for it.
    pub current: ContentItem,
    /// The edit, its new content holding the embedded images.
    pub edit: PatchEdit,
    /// The checks to make of it.
    pub checks: PatchChecks,
    /// How many images were uploaded.
    pub uploaded: usize,
}

/// Embeds the images of the new content of `edit` to `current`.
///
/// Its `attachment:` references (and, with [`PatchImages::upload_images`], its
/// local images) are embedded from the attachments of `store`, those of what
/// is being edited ([`embed_body_over`]).
///
/// `hold` gives the checks of an edit of the content as read
/// ([`hold_to_read`]). Before anything is uploaded, the edit is planned with a
/// stand-in for each image still to be uploaded, so that an edit refused for a
/// reason known by then uploads nothing. An `attachment:` reference matching
/// no attachment fails the call, unless the content holds it already and the
/// edit replaces a section, which may write it back.
///
/// # Errors
///
/// As [`embed_body_over`], [`plan_patch`] and `hold`, or when the content
/// cannot be read again after an upload.
pub async fn embed_patch_images<S: AttachmentStore>(
    api: &dyn AtlassianApi,
    store: &S,
    current: ContentItem,
    edit: PatchEdit,
    hold: &(dyn Fn(&ContentItem, &PatchEdit) -> Result<PatchChecks> + Sync),
    images: PatchImages<'_>,
) -> Result<EmbeddedPatch> {
    let checks = hold(&current, &edit)?;
    if !images.wanted() {
        return Ok(EmbeddedPatch {
            current,
            edit,
            checks,
            uploaded: 0,
        });
    }
    let product = match &current.metadata {
        ContentMetadata::Confluence { .. } => PatchProduct::Confluence,
        ContentMetadata::Jira { .. } => PatchProduct::Jira,
    };
    // An append keeps all that the content holds, so whatever it names is added.
    let held = match &edit {
        PatchEdit::ReplaceSection { .. } => AttachmentRefs::of_stored(current.body_adf.as_ref()),
        PatchEdit::AppendToSection { .. } | PatchEdit::FindReplace { .. } => {
            AttachmentRefs::default()
        }
    };
    let (frontmatter, body) = images
        .input
        .split_at(section_frontmatter_len(images.input)?);
    let with_body = |body: &str| -> Result<PatchEdit> {
        let fragment = parse_fragment(&format!("{frontmatter}{body}"), false, product)?;
        Ok(match &edit {
            PatchEdit::ReplaceSection { section, .. } => PatchEdit::ReplaceSection {
                section: section.clone(),
                content: fragment.content,
            },
            PatchEdit::AppendToSection { section, .. } => PatchEdit::AppendToSection {
                section: section.clone(),
                content: fragment.content,
            },
            PatchEdit::FindReplace { .. } => edit.clone(),
        })
    };
    let embedded = {
        let (current, with_body) = (&current, &with_body);
        embed_body_over(
            store,
            body.to_string(),
            images.body_path,
            images.upload_images,
            images.dry_run,
            images.approve_uploads,
            &LeftAsIs {
                held,
                ..LeftAsIs::default()
            },
            |preview| {
                let preview = with_body(&preview);
                async move { plan_patch(api, current, &preview?, checks).await.map(drop) }
            },
        )
        .await?
    };
    let edit = with_body(&embedded.markdown)?;
    // Read again after an upload, which the question before it may have held
    // up: the edit is made on what is there now.
    let current = if embedded.uploaded > 0 {
        api.get_content(&current.id).await?
    } else {
        current
    };
    let checks = hold(&current, &edit)?;
    Ok(EmbeddedPatch {
        current,
        edit,
        checks,
        uploaded: embedded.uploaded,
    })
}

/// Holds `edit` of `current`, on the site at `instance_url`, to `read`, the
/// section read its new content is.
///
/// Returns `checks` with the version read, unless a version is already
/// expected. For a replace of a section of a Jira description or of a live
/// doc, neither of which a version tells of, they also say whether the section
/// may have changed since it was read ([`PatchChecks::stale_read`]), which
/// [`plan_patch`] acts on.
///
/// # Errors
///
/// Fails when the read is of another page, blog post, issue or site, when the
/// edit appends it (which would repeat the section), when it replaces another
/// section than the one read, or when the content does not start with that
/// section's heading as read (a section edit cannot change a heading, so
/// another would be added below it, or the change dropped). The last two are
/// left to [`plan_patch`]'s version conflict when the page has moved on.
pub fn hold_to_read(
    read: Option<&SectionRead>,
    current: &ContentItem,
    instance_url: &str,
    edit: &PatchEdit,
    checks: PatchChecks,
) -> Result<PatchChecks> {
    hold_to_read_for(
        read,
        current,
        &JiraSectionTarget::Description,
        instance_url,
        edit,
        checks,
    )
}

/// As [`hold_to_read`], checking `jira_target` (`description`, `field` or
/// `comment_id`) when `current` is Jira content.
///
/// # Errors
///
/// Fails under the same conditions as [`hold_to_read`], plus when `read` was
/// taken from a different rich-text field or comment on the same issue.
pub fn hold_to_read_for(
    read: Option<&SectionRead>,
    current: &ContentItem,
    jira_target: &JiraSectionTarget,
    instance_url: &str,
    edit: &PatchEdit,
    mut checks: PatchChecks,
) -> Result<PatchChecks> {
    let source = match read {
        None => return Ok(checks),
        Some(SectionRead::Marked) => None,
        Some(SectionRead::From(source)) => Some(source),
    };
    if let Some(source) = source {
        check_read_of(source, current, jira_target, instance_url)?;
        checks.expected_version = checks.expected_version.or(source.version);
    }
    let (section, content) = match edit {
        PatchEdit::ReplaceSection { section, content } => (section, content),
        PatchEdit::AppendToSection { .. } => bail!(
            "The new content is a read of the whole section, so appending it would repeat what \
             the section holds. Replace the section with it (without `--append`; MCP `append`), \
             or append only the new blocks, without the frontmatter and marker line"
        ),
        PatchEdit::FindReplace { .. } => return Ok(checks),
    };
    // On a page that has moved on, that is the thing to say.
    if let ContentMetadata::Confluence {
        version: Some(version),
        ..
    } = current.metadata
    {
        if checks
            .expected_version
            .is_some_and(|expected| expected != version)
        {
            return Ok(checks);
        }
    }
    let subject = match &current.metadata {
        ContentMetadata::Jira { .. } => jira_target.subject_of(&current.id),
        ContentMetadata::Confluence { .. } => current.id.clone(),
    };
    let body = match &current.body_adf {
        Some(value) if !value.is_null() => serde_json::from_value(value.clone())
            .with_context(|| format!("Failed to parse the current body of {subject}"))?,
        _ => AdfDocument::new(),
    };
    if let Some(at) = source.and_then(|source| source.at.as_ref()) {
        match names_heading_read(&body, section, at)? {
            Some(true) => {}
            Some(false) => bail!(
                "The new content is a read of another section than the one being replaced. \
                 Nothing was changed: name the section it was read from, with the same heading \
                 and occurrence (`--section`/`--occurrence`; MCP `section`/`occurrence`)"
            ),
            None => bail!(
                "The headings named {:?} in {subject} are not those there were when the section \
                 was read. Nothing was changed: read the section again",
                at.heading,
            ),
        }
    }
    if !starts_with_heading(&body, section, content)? {
        bail!(
            "The new content is a section read that does not start with the heading of the \
             section being replaced. Nothing was changed: name the section it was read from, and \
             leave its heading line as read (a section edit cannot change a heading)"
        );
    }
    // A read of a live doc gives a digest, whatever the content is now.
    let unversioned = matches!(
        current.metadata,
        ContentMetadata::Jira { .. } | ContentMetadata::Confluence { live_doc: true, .. }
    );
    checks.stale_read = match source.and_then(|source| source.digest.as_deref()) {
        Some(read) => (section_digest(current, &read_section(&body, section)?)? != read)
            .then_some(StaleRead::Changed),
        None => unversioned.then_some(StaleRead::Unchecked),
    };
    Ok(checks)
}

/// Fails unless `source` is a read of `current` (and `jira_target`), on the
/// site at `instance_url`.
fn check_read_of(
    source: &SectionSource,
    current: &ContentItem,
    jira_target: &JiraSectionTarget,
    instance_url: &str,
) -> Result<()> {
    let target = match &current.metadata {
        ContentMetadata::Confluence { content_type, .. } => Some(*content_type),
        ContentMetadata::Jira { .. } => None,
    };
    let same_jira_target = target.is_some() || source.jira_target.same_target(jira_target);
    // Issue keys are matched in any case, as Jira matches them.
    let other_id = !source.id.is_empty() && !source.id.eq_ignore_ascii_case(&current.id);
    let other_site = !source.instance.is_empty() && !same_site(&source.instance, instance_url);
    if source.content_type == target && same_jira_target && !other_id && !other_site {
        return Ok(());
    }
    let specify_description =
        target.is_none() && source.content_type.is_none() && !same_jira_target;
    let describe =
        |content_type: Option<ConfluenceContentType>, subtarget: &JiraSectionTarget, id: &str| {
            content_type.map_or_else(
                || subtarget.read_of_subject(id, specify_description),
                |ct| format!("{} {id}", ct.noun()),
            )
        };
    let site = if other_site {
        format!(" on {}", source.instance)
    } else {
        String::new()
    };
    bail!(
        "The new content is a read of a section of {}{site}, not of {} being patched. \
         Nothing was changed. To copy it there, remove its frontmatter and marker line",
        describe(source.content_type, &source.jira_target, &source.id),
        describe(target, jira_target, &current.id)
    )
}

/// Why replacing a section of a Jira description, or of a live doc, with a
/// read of it may discard a change made since the read
/// (rust-works/jiraiya#698, rust-works/jiraiya#736).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleRead {
    /// The section's body is not the one that was read.
    Changed,
    /// The read gives no digest of the body, so whether it has changed cannot
    /// be told.
    Unchecked,
}

/// What to do with a replace of a section of a Jira description or of a live
/// doc with a read of it, when the section has changed since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnChangedSection {
    /// Fail. The string, if any, tells the user how to replace it regardless.
    Refuse(Option<&'static str>),
    /// Replace it, with a warning.
    Overwrite,
}

/// The warning of a replace with a read that gives no digest.
const UNCHECKED_READ: &str = "The section read gives no `digest` (one made by an earlier version \
     of jiraiya gives none, nor does one without its frontmatter), so whether the section has \
     changed since it was read cannot be told: what it holds now is replaced. Read the section \
     again to have that checked";

/// The warning of a replace of a section that has changed since it was read.
const CHANGED_OVERWRITTEN: &str = "The section has changed since it was read: replacing it \
     discards what was changed. The diff shows what is replaced";

/// What a replace of a section of the issue or live doc `id`, with a read that
/// may be stale, has to say before it is made: the warning to give with it, if any.
///
/// # Errors
///
/// Fails when the section has changed and `on_changed` refuses to replace it.
fn check_stale_read(
    id: &str,
    stale: Option<StaleRead>,
    on_changed: OnChangedSection,
) -> Result<Option<&'static str>> {
    match (stale, on_changed) {
        (None, _) => Ok(None),
        (Some(StaleRead::Unchecked), _) => Ok(Some(UNCHECKED_READ)),
        (Some(StaleRead::Changed), OnChangedSection::Overwrite) => Ok(Some(CHANGED_OVERWRITTEN)),
        (Some(StaleRead::Changed), OnChangedSection::Refuse(how)) => {
            let how = how.map_or_else(String::new, |how| {
                format!(", or, to replace what it holds now regardless, {how}")
            });
            bail!(
                "The section of {id} being replaced has changed since it was read, so replacing \
                 it with this read would discard what was changed. Nothing was changed. Read the \
                 section again and make the edit on that{how}"
            )
        }
    }
}

/// What an edit checks before it is made.
#[derive(Debug, Clone, Copy)]
pub struct PatchChecks {
    /// The version of the page or blog post the caller read; the edit is
    /// refused when it has moved on. Jira issues have no version.
    pub expected_version: Option<u32>,
    /// What to do when the edit drops the highlight of open inline comments.
    pub on_detach: OnDetach,
    /// What to do when the page or blog post holds media whose attachment
    /// Confluence cannot find, which writing the body back would unlink.
    /// Jira issues ignore it.
    pub on_unknown_media: OnUnknownMedia,
    /// What to do when the draft of a published page or blog post in the
    /// Confluence editor differs from it. Jira issues ignore it.
    pub on_editor_draft: OnEditorDraft,
    /// Set by [`hold_to_read`] when a section of a Jira description or of a
    /// live doc is replaced with a read that may predate a change to it. `None`
    /// otherwise.
    pub stale_read: Option<StaleRead>,
    /// What to do when [`Self::stale_read`] says the section has changed.
    pub on_changed_section: OnChangedSection,
}

/// An edit checked against the item as it stands, ready to send.
#[derive(Debug, Clone)]
pub struct PatchPlan {
    /// The page, blog post or issue.
    pub id: String,
    /// What the edit does, as a phrase.
    pub summary: String,
    /// Where it applies.
    pub target: String,
    /// Matches found by a find and replace.
    pub matches: Option<usize>,
    /// The edited body, validated.
    pub body: ValidatedAdfDocument,
    /// The page, blog post or issue the edit was made on, as read.
    read: ContentItem,
    /// The version of the page or blog post the edit was made on.
    pub base_version: Option<u32>,
    /// The version the write is sent as, for a page or blog post; `None` when
    /// there is nothing to write. Confluence may make no such version (see
    /// [`send_patch`]).
    pub next_version: Option<u32>,
    /// Whether the edit leaves the body as it is, so that nothing is sent.
    /// The body is compared as ADF, setting aside what carries no content.
    pub unchanged: bool,
    /// Warnings to show with the edit.
    pub warnings: Vec<String>,
    /// Original `<ri:attachment>` elements rebuilt from storage format for
    /// unchanged `id=UNKNOWN_MEDIA_ID` media on the page or blog post
    /// (rust-works/jiraiya#532).
    pub rebuilt_media: Option<RebuiltMedia>,
    /// The change as a unified diff of the JFM.
    pub diff: String,
}

/// Plans `edit` of `current`, the page, blog post or issue as just read.
///
/// Fails when a page or blog post is neither current nor a draft, when it
/// has moved on from `checks.expected_version`, when the edit cannot be
/// made (see [`apply_patch`]), when the result is not valid ADF, or when it
/// drops the highlight of an open inline comment and `checks.on_detach`
/// refuses that, or when a page or blog post holds media whose attachment
/// Confluence cannot find and `checks.on_unknown_media` refuses unlinking
/// them (rust-works/jiraiya#483), or is published and has a draft in the
/// Confluence editor that differs from it and `checks.on_editor_draft`
/// refuses that (rust-works/jiraiya#485), or when it replaces a section of a
/// Jira description or a live doc that has changed since the read it is
/// replaced with, and `checks.on_changed_section` refuses that
/// (rust-works/jiraiya#698, rust-works/jiraiya#736).
///
/// An edit that leaves the body as it is (rust-works/jiraiya#598) is planned
/// as [`PatchPlan::unchanged`]. It writes nothing, so the checks of what a
/// write would lose, which read the inline comments and the editor's draft,
/// are not made, nor are the warnings about what it would change given.
pub async fn plan_patch(
    api: &dyn AtlassianApi,
    current: &ContentItem,
    edit: &PatchEdit,
    checks: PatchChecks,
) -> Result<PatchPlan> {
    let id = current.id.clone();
    let jira_target = api.jira_target();
    let subject = match &current.metadata {
        ContentMetadata::Jira { .. } => jira_target.subject_of(&id),
        ContentMetadata::Confluence { .. } => id.clone(),
    };
    let (base_version, next_version) = match &current.metadata {
        ContentMetadata::Confluence {
            content_type,
            status,
            version,
            ..
        } => {
            let status = PageStatus::of_content(*content_type, &id, status.as_deref())?;
            if let (Some(expected), Some(version)) = (checks.expected_version, *version) {
                if expected != version {
                    return Err(AtlassianError::VersionConflict {
                        content_type: *content_type,
                        page_id: id,
                        based_on: expected,
                        current: Some(version),
                    }
                    .into());
                }
            }
            (
                *version,
                version.map(|version| status.next_version(version)),
            )
        }
        ContentMetadata::Jira { .. } => (None, None),
    };

    let before = match &current.body_adf {
        Some(value) if !value.is_null() => serde_json::from_value(value.clone())
            .with_context(|| format!("Failed to parse the current body of {subject}"))?,
        _ => AdfDocument::new(),
    };
    let patched = match apply_patch(&before, edit) {
        Ok(patched) => patched,
        // A change made since the section was read may be why the edit cannot
        // be made, as when a block was moved out of the section with its id:
        // that is the thing to say.
        Err(err) => {
            check_stale_read(&subject, checks.stale_read, checks.on_changed_section)?;
            return Err(err);
        }
    };
    let unchanged = adf_compare::same_body(
        &patched.doc,
        &serde_json::to_value(&before).context("Failed to serialize ADF document")?,
    );
    let next_version = next_version.filter(|_| !unchanged);
    let diff = jfm_diff(&before, &patched.doc)?;
    // A reference the body holds already, such as in a section the edit does
    // not touch, is written back.
    let stored = AttachmentRefs::of_doc(&before);
    let body = ValidatedAdfDocument::try_new_over(patched.doc, None, &stored)?;
    // The whole body is checked, as new content may land in a quote or panel.
    if matches!(current.metadata, ContentMetadata::Jira { .. }) && !unchanged {
        match &jira_target {
            JiraSectionTarget::Comment { .. } => {
                check_comment_body(&body, "the edit")?;
                check_marks(&body)?;
            }
            JiraSectionTarget::Field {
                id: field_id,
                name: Some(name),
            } => {
                check_marks(&body)
                    .with_context(|| format!("Field '{name}' ({field_id}) cannot be sent"))?;
            }
            JiraSectionTarget::Field {
                id: field_id,
                name: None,
            } => {
                check_marks(&body).with_context(|| format!("Field {field_id} cannot be sent"))?;
            }
            JiraSectionTarget::Description => {
                check_marks(&body)?;
            }
        }
    }

    let mut warnings = patched.warnings;
    // An edit that sends nothing makes no version to describe.
    if !unchanged {
        warnings.extend(draft_message_warning(api.version_message(), current));
    }
    // An edit that sends nothing discards nothing.
    if !unchanged {
        let warning = check_stale_read(&subject, checks.stale_read, checks.on_changed_section)?;
        warnings.extend(warning.map(str::to_string));
    }
    let mut rebuilt_media = None;
    if let ContentMetadata::Confluence { content_type, .. } = current.metadata {
        // The untouched blocks are written back too: unchanged media in the
        // trash is rebuilt from storage format, while any unmatchable unknown
        // media is refused unless unlinking is allowed.
        if !unchanged {
            let (media_warnings, rebuilt) = resolve_write_media(
                api,
                current,
                &body,
                BodyWrite::Document,
                content_type,
                &id,
                checks.on_unknown_media,
            )
            .await?;
            warnings.extend(media_warnings);
            rebuilt_media = rebuilt;
        }
        if !unchanged {
            if let PatchEdit::ReplaceSection { content, .. }
            | PatchEdit::AppendToSection { content, .. } = edit
            {
                let inserted = AdfDocument {
                    content: content.clone(),
                    ..AdfDocument::new()
                };
                warnings.extend(body_warnings(&inserted, LinkWrite::Update));
            }
            warnings.extend(check_write_anchors(api, &id, current, &body, checks.on_detach).await?);
            warnings.extend(check_write_draft(api, &id, current, checks.on_editor_draft).await?);
        }
    }

    Ok(PatchPlan {
        id,
        summary: patched.summary,
        target: patched.target,
        matches: patched.matches,
        body,
        read: current.clone(),
        base_version,
        next_version,
        unchanged,
        warnings,
        rebuilt_media,
        diff,
    })
}

/// Repeats the checks of what sending `plan` could lose, some time after it
/// was made, as after a confirmation prompt: see [`recheck_write_with_media`].
///
/// A Jira issue has no inline comments or editor draft to check;
/// [`send_patch`] reads its description again.
pub async fn recheck_patch(
    api: &dyn AtlassianApi,
    plan: &PatchPlan,
    checks: PatchChecks,
) -> Result<Vec<String>> {
    if api.backend_name() == "jira" {
        return Ok(Vec::new());
    }
    let (warnings, _) = recheck_write_with_media(
        api,
        &plan.read,
        &plan.body,
        checks.on_detach,
        checks.on_editor_draft,
        checks.on_unknown_media,
    )
    .await?;
    Ok(warnings)
}

/// Sends `plan`, unless it is [`PatchPlan::unchanged`].
///
/// A page or blog post is updated on condition that it is still at the
/// version the edit was made on, so a change made since is refused with a
/// version conflict. Jira cannot update on a condition, so the issue's
/// description is read again first and the edit refused if it has changed;
/// a change made between that read and the update is still overwritten.
/// Only the description of an issue is sent.
///
/// Returns the version a page or blog post is still at when Confluence
/// accepted the update but made no new one (see
/// [`AtlassianApi::update_content`]).
pub async fn send_patch(api: &dyn AtlassianApi, plan: &PatchPlan) -> Result<Option<u32>> {
    if plan.unchanged {
        return Ok(None);
    }
    if api.backend_name() == "jira" {
        let now = api.get_content(&plan.id).await?;
        if !same_body(now.body_adf.as_ref(), plan.read.body_adf.as_ref()) {
            bail!(
                "{} changed while the edit was being made. Nothing was \
                 written: make the edit again",
                api.jira_target().changed_while_editing(&plan.id)
            );
        }
    }
    match &plan.rebuilt_media {
        Some(rebuilt) => {
            api.update_rebuilt_content(&plan.id, &plan.body, rebuilt, None, plan.base_version)
                .await
        }
        None => {
            api.update_content(&plan.id, &plan.body, None, plan.base_version)
                .await
        }
    }
}

/// Whether two bodies as read are the same, an absent body being a `null` one.
fn same_body(a: Option<&serde_json::Value>, b: Option<&serde_json::Value>) -> bool {
    let null = serde_json::Value::Null;
    a.unwrap_or(&null) == b.unwrap_or(&null)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf_patch::{Matches, ReadAt, SectionSelector};
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_api::ConfluenceApi;
    use crate::atlassian::confluence_media::UNKNOWN_MEDIA_ID;
    use crate::atlassian::confluence_types::ConfluenceContentType;
    use crate::atlassian::jira_api::JiraApi;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A body with a macro, a section to edit, and a section holding the
    /// highlight of inline comment 101 (marker `a`).
    fn body() -> serde_json::Value {
        json!({"version": 1, "type": "doc", "content": [
            {"type": "extension", "attrs": {
                "extensionType": "com.atlassian.confluence.macro.core",
                "extensionKey": "toc", "parameters": {"macroParams": {}}}},
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Install"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Run it."}]},
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Usage"}]},
            {"type": "paragraph", "content": [
                {"type": "text", "text": "Call it "},
                {"type": "text", "text": "carefully", "marks": [{"type": "annotation",
                    "attrs": {"annotationType": "inlineComment", "id": "a"}}]},
                {"type": "text", "text": "."}]}
        ]})
    }

    fn page_json(version: u32, status: &str, body: &serde_json::Value) -> serde_json::Value {
        json!({
            "id": "12345", "title": "Old", "status": status, "spaceId": "98765",
            "version": {"number": version},
            "body": {"atlas_doc_format": {"value": body.to_string()}}
        })
    }

    /// A page `12345` at `version` with [`body`], its space, its inline
    /// comment 101 (open, on marker `a`), and an update that succeeds.
    async fn mock_page(version: u32, status: &str) -> MockServer {
        mock_page_with(version, status, &body()).await
    }

    /// [`mock_page`] with `page_body` in place of [`body`].
    async fn mock_page_with(
        version: u32,
        status: &str,
        page_body: &serde_json::Value,
    ) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("body-format", "atlas_doc_format"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(page_json(version, status, page_body)),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/inline-comments"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"results": [{
                    "id": "101", "resolutionStatus": "open",
                    "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
                    "properties": {"inlineMarkerRef": "a", "inlineOriginalSelection": "carefully"}
                }]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        server
    }

    fn confluence(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    fn section(heading: &str) -> SectionSelector {
        SectionSelector {
            heading: heading.to_string(),
            level: None,
            occurrence: None,
        }
    }

    fn replace(heading: &str, markdown: &str) -> PatchEdit {
        PatchEdit::ReplaceSection {
            section: section(heading),
            content: parse_fragment(markdown, false, PatchProduct::Confluence)
                .unwrap()
                .content,
        }
    }

    const REFUSE: PatchChecks = PatchChecks {
        stale_read: None,
        on_changed_section: OnChangedSection::Refuse(None),
        expected_version: None,
        on_detach: OnDetach::Refuse(Some("pass --detach-comments")),
        on_unknown_media: OnUnknownMedia::Refuse(Some("pass --unlink-media")),
        on_editor_draft: OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft")),
    };

    /// The bodies of the updates `server` received, as ADF.
    async fn sent(server: &MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap())
            .collect()
    }

    /// Plans and sends `edit` of page 12345 on `server`.
    async fn patch_page(
        server: &MockServer,
        edit: &PatchEdit,
        checks: PatchChecks,
    ) -> Result<PatchPlan> {
        let confluence = confluence(server);
        let api = confluence.content(ConfluenceContentType::Page);
        let current = api.get_content("12345").await?;
        let plan = plan_patch(&api, &current, edit, checks).await?;
        send_patch(&api, &plan).await?;
        Ok(plan)
    }

    #[tokio::test]
    async fn a_section_edit_sends_the_rest_of_the_page_as_it_was() {
        let server = mock_page(3, "current").await;
        let plan = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap();
        assert_eq!(plan.base_version, Some(3));
        assert_eq!(plan.next_version, Some(4));
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(
            plan.diff.contains("-Run it.\n+Build it.\n"),
            "{}",
            plan.diff
        );

        let sent = sent(&server).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["version"]["number"], 4);
        assert_eq!(sent[0]["title"], "Old");
        let written: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        let mut expected = body();
        expected["content"][2] = json!({"type": "paragraph", "content": [
            {"type": "text", "text": "Build it."}]});
        assert_eq!(written, expected);
    }

    /// Media in the trash in a section the edit does not touch is rebuilt
    /// from the page's storage format when its `<ri:attachment>` names a file,
    /// and refused unless unlinked when storage holds `UNKNOWN_ATTACHMENT`
    /// (rust-works/jiraiya#483, rust-works/jiraiya#532).
    #[tokio::test]
    async fn media_in_the_trash_outside_the_edit_is_rebuilt_or_refused() {
        let mut page_body = body();
        page_body["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "file", "id": UNKNOWN_MEDIA_ID, "collection": ""}}
            ]}));

        // Storage holds a cross-page `<ri:attachment>`: patch succeeds without
        // `--unlink-media` and `PUT`s `representation: "storage"` with the
        // original `<ri:attachment>` spliced in.
        let server = mock_page_with(3, "current", &page_body).await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("body-format", "storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "12345", "title": "Old", "status": "current", "spaceId": "98765",
                "version": {"number": 3},
                "body": {"storage": {"representation": "storage", "value":
                    "<p>Run it.</p><ac:image><ri:attachment ri:filename=\"diagram.png\"><ri:page ri:content-title=\"Specs\" /></ri:attachment></ac:image>"
                }}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/contentbody/convert/async/storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"asyncId": "conv-1"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/contentbody/convert/async/conv-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "COMPLETED",
                "representation": "storage",
                "value": "<p>Build it.</p><ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>"
            })))
            .mount(&server)
            .await;

        let confluence_api = confluence(&server);
        let api = confluence_api.content(ConfluenceContentType::Page);
        let current = api.get_content("12345").await.unwrap();
        let plan = plan_patch(&api, &current, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap();
        assert!(plan.rebuilt_media.is_some());
        assert!(recheck_patch(&api, &plan, REFUSE).await.unwrap().is_empty());
        send_patch(&api, &plan).await.unwrap();
        let sent_rebuilt = sent(&server).await;
        assert_eq!(sent_rebuilt.len(), 1);
        assert_eq!(sent_rebuilt[0]["body"]["representation"], "storage");
        assert!(sent_rebuilt[0]["body"]["value"]
            .as_str()
            .unwrap()
            .contains("<ri:attachment ri:filename=\"diagram.png\"><ri:page ri:content-title=\"Specs\" /></ri:attachment>"));

        // Storage already holds `UNKNOWN_ATTACHMENT`: refused unless unlinked.
        let server = mock_page_with(3, "current", &page_body).await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("body-format", "storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "12345", "title": "Old", "status": "current", "spaceId": "98765",
                "version": {"number": 3},
                "body": {"storage": {"representation": "storage", "value":
                    "<ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>"
                }}
            })))
            .mount(&server)
            .await;

        let err = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("pass --unlink-media"), "{err}");
        assert!(sent(&server).await.is_empty());

        let allowed = PatchChecks {
            on_unknown_media: OnUnknownMedia::Unlink,
            ..REFUSE
        };
        let plan = patch_page(&server, &replace("Install", "Build it."), allowed)
            .await
            .unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("UNKNOWN_ATTACHMENT")),
            "{:?}",
            plan.warnings
        );
        assert_eq!(sent(&server).await.len(), 1);
    }

    /// An edit of a page whose draft in the Confluence editor holds changes
    /// is refused unless overwriting it is allowed (rust-works/jiraiya#485).
    #[tokio::test]
    async fn an_edit_over_unpublished_editor_changes_is_refused_unless_allowed() {
        let server = mock_page(3, "current").await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Old",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let err = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("pass --overwrite-editor-draft"), "{err}");
        assert!(sent(&server).await.is_empty());
        let allowed = PatchChecks {
            on_editor_draft: OnEditorDraft::Overwrite,
            ..REFUSE
        };
        let plan = patch_page(&server, &replace("Install", "Build it."), allowed)
            .await
            .unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("in the Confluence editor differs")),
            "{:?}",
            plan.warnings
        );
        assert_eq!(sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_page_at_another_version_than_the_one_read_is_refused() {
        let server = mock_page(3, "current").await;
        let checks = PatchChecks {
            expected_version: Some(2),
            ..REFUSE
        };
        let err = patch_page(&server, &replace("Install", "Build it."), checks)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::VersionConflict {
                    based_on: 2,
                    current: Some(3),
                    ..
                })
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_page_that_changes_after_the_read_is_not_overwritten() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(
                3,
                "current",
                &body(),
            )))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(
                4,
                "current",
                &body(),
            )))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;
        let err = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::VersionConflict {
                    based_on: 3,
                    current: Some(4),
                    ..
                })
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn dropping_an_open_comments_highlight_is_refused_unless_allowed() {
        let server = mock_page(3, "current").await;
        let err = patch_page(&server, &replace("Usage", "Rewritten."), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "Refusing to write page 12345: the new body drops the highlight of 1 open inline \
                 comment (comment 101 on \"carefully\")"
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());

        let allowed = PatchChecks {
            on_detach: OnDetach::Allow,
            ..REFUSE
        };
        let plan = patch_page(&server, &replace("Usage", "Rewritten."), allowed)
            .await
            .unwrap();
        assert!(plan.warnings[0].starts_with("detaching 1 open inline comment"));
        assert_eq!(sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn rewording_a_highlight_warns_and_keeps_the_mark() {
        let server = mock_page(3, "current").await;
        let edit = PatchEdit::FindReplace {
            section: None,
            find: "carefully".to_string(),
            replace: "gently".to_string(),
            matches: Matches::Only,
        };
        let plan = patch_page(&server, &edit, REFUSE).await.unwrap();
        assert_eq!(
            plan.warnings,
            ["inline comment 101 will highlight \"gently\" instead of \"carefully\""]
        );
        assert_eq!(plan.matches, Some(1));
        let written: serde_json::Value =
            serde_json::from_str(sent(&server).await[0]["body"]["value"].as_str().unwrap())
                .unwrap();
        let mut expected = body();
        expected["content"][4]["content"][1]["text"] = json!("gently");
        assert_eq!(written, expected);
    }

    #[tokio::test]
    async fn new_content_gets_the_link_warnings_of_a_write() {
        let server = mock_page(3, "current").await;
        let edit = replace("Install", "See [docs](https://example.com \"Docs\").");
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let current = api.get_content("12345").await.unwrap();
        let plan = plan_patch(&api, &current, &edit, REFUSE).await.unwrap();
        assert_eq!(plan.warnings.len(), 1);
        assert!(
            plan.warnings[0].contains("link's title"),
            "{:?}",
            plan.warnings
        );
    }

    #[tokio::test]
    async fn a_trashed_page_is_not_edited() {
        let server = mock_page(3, "trashed").await;
        let err = patch_page(&server, &replace("Install", "x"), REFUSE)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::PageNotWritable { .. })
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_body_is_an_error() {
        let server = mock_page(3, "current").await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let mut current = api.get_content("12345").await.unwrap();
        current.body_adf = Some(json!({"content": 3}));
        let err = plan_patch(&api, &current, &replace("Install", "x"), REFUSE)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse the current body of 12345");
    }

    // ── Jira ────────────────────────────────────────────────────────

    fn description() -> serde_json::Value {
        json!({"version": 1, "type": "doc", "content": [
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Steps"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "One."}]},
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Notes"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Keep."}]}
        ]})
    }

    fn issue_json(description: &serde_json::Value) -> serde_json::Value {
        json!({"key": "PROJ-1", "fields": {"summary": "S", "description": description}})
    }

    /// Issue PROJ-1, read first with `first` as its description and then
    /// with `then`, accepting updates.
    async fn mock_issue(first: &serde_json::Value, then: &serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_json(first)))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_json(then)))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        server
    }

    async fn patch_issue(server: &MockServer, edit: &PatchEdit) -> Result<PatchPlan> {
        let api = JiraApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token")?);
        let current = api.get_content("PROJ-1").await?;
        let plan = plan_patch(&api, &current, edit, REFUSE).await?;
        send_patch(&api, &plan).await?;
        Ok(plan)
    }

    fn jira_replace(heading: &str, markdown: &str) -> PatchEdit {
        PatchEdit::ReplaceSection {
            section: section(heading),
            content: parse_fragment(markdown, false, PatchProduct::Jira)
                .unwrap()
                .content,
        }
    }

    #[tokio::test]
    async fn an_issue_edit_sends_only_the_description_with_the_rest_unchanged() {
        let server = mock_issue(&description(), &description()).await;
        let plan = patch_issue(&server, &jira_replace("Steps", "Two."))
            .await
            .unwrap();
        assert_eq!(plan.next_version, None);
        let sent = sent(&server).await;
        assert_eq!(sent.len(), 1);
        let mut expected = description();
        expected["content"][1]["content"][0]["text"] = json!("Two.");
        assert_eq!(sent[0], json!({"fields": {"description": expected}}));
    }

    #[tokio::test]
    async fn an_issue_whose_description_changed_meanwhile_is_not_written() {
        let mut changed = description();
        changed["content"][3]["content"][0]["text"] = json!("Someone else's note.");
        let server = mock_issue(&description(), &changed).await;
        let err = patch_issue(&server, &jira_replace("Steps", "Two."))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "The description of PROJ-1 changed while the edit was being made. Nothing was \
             written: make the edit again"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_issue_edit_refuses_a_mark_jira_refuses_where_the_content_lands() {
        // The code block is at the top level of the new content, where Jira
        // takes its `breakout`, and in a panel once it is in the description
        // (issue rust-works/jiraiya#529).
        let panel = json!({"version": 1, "type": "doc", "content": [
            {"type": "panel", "attrs": {"panelType": "info"}, "content": [
                {"type": "heading", "attrs": {"level": 2},
                 "content": [{"type": "text", "text": "Steps"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "One."}]}
            ]}
        ]});
        let server = mock_issue(&panel, &panel).await;
        let edit = jira_replace("Steps", "```\ncode\n```\n{breakout=wide}\n");
        let err = patch_issue(&server, &edit).await.unwrap_err().to_string();
        assert!(
            err.contains("`breakout` on a `codeBlock` in a `panel`"),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_issue_without_a_description_has_no_section_or_text() {
        let server = mock_issue(&json!(null), &json!(null)).await;
        let err = patch_issue(&server, &jira_replace("Steps", "Two."))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "There is no heading \"Steps\": the document has no headings"
        );
        assert!(same_body(None, Some(&json!(null))));
        assert!(!same_body(None, Some(&json!({}))));
    }

    // ── Section reads of a description (rust-works/jiraiya#698) ─────

    /// A read of the `Steps` section of issue PROJ-1 on `server`, taken when
    /// its description was [`description`].
    fn steps_read(server: &MockServer) -> String {
        steps_read_of(server, description())
    }

    /// [`steps_read`], taken when the description was `body`.
    fn steps_read_of(server: &MockServer, body: serde_json::Value) -> String {
        let item = ContentItem {
            id: "PROJ-1".to_string(),
            title: "S".to_string(),
            body_adf: Some(body),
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
        };
        crate::atlassian::section_view::section_document(&item, &server.uri(), &section("Steps"))
            .unwrap()
    }

    /// `document` without its `digest` line, as an earlier version read it.
    fn without_digest(document: &str) -> String {
        document
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("digest: "))
            .collect()
    }

    /// Replaces the `Steps` section of PROJ-1 on `server` with `document`.
    async fn put_back(
        server: &MockServer,
        document: &str,
        on_changed_section: OnChangedSection,
    ) -> Result<PatchPlan> {
        let Fragment { content, read } = parse_fragment(document, false, PatchProduct::Jira)?;
        let edit = PatchEdit::ReplaceSection {
            section: section("Steps"),
            content,
        };
        let api = JiraApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token")?);
        let current = api.get_content("PROJ-1").await?;
        let checks = PatchChecks {
            on_changed_section,
            ..REFUSE
        };
        let checks = hold_to_read(read.as_ref(), &current, &server.uri(), &edit, checks)?;
        let plan = plan_patch(&api, &current, &edit, checks).await?;
        send_patch(&api, &plan).await?;
        Ok(plan)
    }

    /// [`description`] with `blocks` as the body of its `Steps` section.
    fn with_steps(blocks: &[serde_json::Value]) -> serde_json::Value {
        let mut description = description();
        let content = description["content"].as_array_mut().unwrap();
        content.splice(1..2, blocks.iter().cloned());
        description
    }

    fn paragraph(text: &str) -> serde_json::Value {
        json!({"type": "paragraph", "content": [{"type": "text", "text": text}]})
    }

    const REFUSE_CHANGED: OnChangedSection = OnChangedSection::Refuse(Some("pass --overwrite"));

    #[tokio::test]
    async fn a_section_changed_since_it_was_read_is_replaced_only_when_asked() {
        for steps in [
            // Reworded, added to, formatted and emptied.
            vec![paragraph("Newer.")],
            vec![paragraph("One."), paragraph("Newer.")],
            vec![json!({"type": "paragraph", "content": [
                {"type": "text", "text": "One.", "marks": [{"type": "strong"}]}]})],
            vec![],
        ] {
            let changed = with_steps(&steps);
            let server = mock_issue(&changed, &changed).await;
            let edited = steps_read(&server).replace("One.", "Two.");
            let err = put_back(&server, &edited, REFUSE_CHANGED)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                "The section of PROJ-1 being replaced has changed since it was read, so \
                 replacing it with this read would discard what was changed. Nothing was \
                 changed. Read the section again and make the edit on that, or, to replace what \
                 it holds now regardless, pass --overwrite"
            );
            let err = put_back(&server, &edited, OnChangedSection::Refuse(None))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.ends_with("and make the edit on that"), "{err}");
            assert!(sent(&server).await.is_empty(), "{steps:?}");

            let plan = put_back(&server, &edited, OnChangedSection::Overwrite)
                .await
                .unwrap();
            assert_eq!(plan.warnings, [CHANGED_OVERWRITTEN]);
            assert_eq!(
                sent(&server).await,
                [json!({"fields": {"description": with_steps(&[paragraph("Two.")])}})],
                "{steps:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_change_is_what_is_said_when_it_stops_the_edit() {
        // Read with no body, and put back as read once the section has one.
        let changed = description();
        let server = mock_issue(&changed, &changed).await;
        let read = steps_read_of(&server, with_steps(&[]));
        let err = put_back(&server, &read, REFUSE_CHANGED)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("has changed since it was read"), "{err}");
        let err = put_back(&server, &read, OnChangedSection::Overwrite)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("is empty besides a copy of its heading"),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_section_read_replaces_a_section_that_holds_what_was_read() {
        // Another section has changed, and the section has gained what
        // carries no content.
        let mut now = description();
        now["content"][3] = paragraph("Someone else's note.");
        now["content"][1] = json!({"type": "paragraph", "attrs": {"localId": "a1"}, "content": [
            {"type": "text", "text": "On"}, {"type": "text", "text": "e."}]});
        let server = mock_issue(&now, &now).await;
        let edited = steps_read(&server).replace("One.", "Two.");
        let plan = put_back(&server, &edited, REFUSE_CHANGED).await.unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        let mut expected = now.clone();
        expected["content"][1] = paragraph("Two.");
        assert_eq!(
            sent(&server).await,
            [json!({"fields": {"description": expected}})]
        );
    }

    #[tokio::test]
    async fn putting_back_what_a_changed_section_now_holds_is_not_refused() {
        let changed = with_steps(&[paragraph("Two.")]);
        let server = mock_issue(&changed, &changed).await;
        let edited = steps_read(&server).replace("One.", "Two.");
        let plan = put_back(&server, &edited, REFUSE_CHANGED).await.unwrap();
        assert!(plan.unchanged);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_section_read_without_a_digest_replaces_the_section_with_a_warning() {
        let changed = with_steps(&[paragraph("Newer.")]);
        let server = mock_issue(&changed, &changed).await;
        let read = steps_read(&server).replace("One.", "Two.");
        let (_, marked) = read.split_once("\n---\n").unwrap();
        for document in [without_digest(&read), marked.to_string()] {
            let plan = put_back(&server, &document, REFUSE_CHANGED).await.unwrap();
            assert_eq!(plan.warnings, [UNCHECKED_READ], "{document}");
        }
        assert_eq!(sent(&server).await.len(), 2);

        // Nothing is said of an edit that sends nothing.
        let unedited = without_digest(&steps_read(&server)).replace("One.", "Newer.");
        let plan = put_back(&server, &unedited, REFUSE_CHANGED).await.unwrap();
        assert!(plan.unchanged);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[test]
    fn only_a_replace_of_a_jira_section_with_a_read_is_compared() {
        let Fragment { content, read } = section_read("Install");
        let edit = replace_with("Install", content);
        let checks = hold_to_read(read.as_ref(), &current(), SITE, &edit, unchecked()).unwrap();
        assert_eq!(checks.stale_read, None);
        // A find and replace takes no content, so there is nothing to compare.
        let find = PatchEdit::FindReplace {
            section: None,
            find: "Run".to_string(),
            replace: "Walk".to_string(),
            matches: Matches::Only,
        };
        let marked = SectionRead::Marked;
        let checks = hold_to_read(Some(&marked), &current(), SITE, &find, unchecked()).unwrap();
        assert_eq!(checks.stale_read, None);
    }

    // ── Edits that change nothing (rust-works/jiraiya#598) ──────────

    /// Edits of [`body`] and [`description`] that leave them as they are:
    /// text replaced by itself, and a section given the body it has.
    fn no_ops(heading: &str, has: &str, product: PatchProduct) -> [PatchEdit; 2] {
        [
            PatchEdit::FindReplace {
                section: None,
                find: has.to_string(),
                replace: has.to_string(),
                matches: Matches::Only,
            },
            PatchEdit::ReplaceSection {
                section: section(heading),
                content: parse_fragment(has, false, product).unwrap().content,
            },
        ]
    }

    #[tokio::test]
    async fn a_page_or_blog_post_edit_that_changes_nothing_sends_and_checks_nothing() {
        for edit in no_ops("Install", "Run it.", PatchProduct::Confluence) {
            // Version 3, so that a sent update would have been version 4.
            let server = mock_page(3, "current").await;
            let plan = patch_page(&server, &edit, REFUSE).await.unwrap();
            assert!(plan.unchanged, "{edit:?}");
            assert_eq!(plan.base_version, Some(3));
            assert_eq!(plan.next_version, None);
            assert_eq!(plan.diff, "");
            assert!(sent(&server).await.is_empty());
            let paths: Vec<String> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|r| r.url.path().to_string())
                .collect();
            assert!(
                !paths.iter().any(|p| p.ends_with("/inline-comments")),
                "{paths:?}"
            );
        }

        let server = MockServer::start().await;
        crate::test_support::mount_sectioned_content(&server, ConfluenceContentType::BlogPost, "7")
            .await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::BlogPost);
        let current = api.get_content("7").await.unwrap();
        let [edit, _] = no_ops("Install", "Run it.", PatchProduct::Confluence);
        let plan = plan_patch(&api, &current, &edit, REFUSE).await.unwrap();
        assert!(plan.unchanged);
        send_patch(&api, &plan).await.unwrap();
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_warns_of_nothing_a_write_would_do() {
        // A link Confluence would replace on an update.
        let link = "[x](tel:+1)";
        let inserted = parse_fragment(link, false, PatchProduct::Confluence)
            .unwrap()
            .content;
        let doc = AdfDocument {
            content: inserted.clone(),
            ..AdfDocument::new()
        };
        assert_eq!(body_warnings(&doc, LinkWrite::Update).len(), 1);
        let mut page_body = body();
        page_body["content"][2] = serde_json::to_value(&inserted[0]).unwrap();
        let server = mock_page_with(3, "current", &page_body).await;
        let edit = replace("Install", link);
        let plan = patch_page(&server, &edit, REFUSE).await.unwrap();
        assert!(plan.unchanged);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_says_nothing_of_unlinking_media() {
        // Issue rust-works/jiraiya#808.
        let mut page_body = body();
        page_body["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "file", "id": UNKNOWN_MEDIA_ID, "collection": ""}}
            ]}));
        let server = mock_page_with(3, "current", &page_body).await;
        for on_unknown_media in [REFUSE.on_unknown_media, OnUnknownMedia::Unlink] {
            let checks = PatchChecks {
                on_unknown_media,
                ..REFUSE
            };
            let [edit, _] = no_ops("Install", "Run it.", PatchProduct::Confluence);
            let plan = patch_page(&server, &edit, checks).await.unwrap();
            assert!(plan.unchanged);
            assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        }
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_still_checks_the_version_read() {
        let server = mock_page(3, "current").await;
        let checks = PatchChecks {
            expected_version: Some(2),
            ..REFUSE
        };
        let [edit, _] = no_ops("Install", "Run it.", PatchProduct::Confluence);
        let err = patch_page(&server, &edit, checks).await.unwrap_err();
        assert!(err.to_string().starts_with("Version conflict"), "{err}");
    }

    #[tokio::test]
    async fn an_issue_edit_that_changes_nothing_sends_nothing() {
        for edit in no_ops("Steps", "One.", PatchProduct::Jira) {
            let server = mock_issue(&description(), &description()).await;
            let plan = patch_issue(&server, &edit).await.unwrap();
            assert!(plan.unchanged, "{edit:?}");
            // Nor is the description read a second time.
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_sent_edit_reports_the_version_confluence_kept() {
        // Issue rust-works/jiraiya#596.
        let server = mock_page(3, "current").await;
        crate::test_support::mount_kept_version(&server, "pages", "12345", 3).await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let current = api.get_content("12345").await.unwrap();
        let plan = plan_patch(&api, &current, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap();
        assert_eq!(send_patch(&api, &plan).await.unwrap(), Some(3));
    }

    // ── Fragments ───────────────────────────────────────────────────

    #[test]
    fn a_fragment_is_markdown_or_an_adf_document() {
        for product in [PatchProduct::Confluence, PatchProduct::Jira] {
            let markdown = parse_fragment("Some *text*.", false, product)
                .unwrap()
                .content;
            let adf = parse_fragment(
                &json!({"version": 1, "type": "doc", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]})
                .to_string(),
                true,
                product,
            )
            .unwrap()
            .content;
            assert_eq!(markdown[0].node_type, "paragraph");
            assert_eq!(adf, vec![AdfNode::paragraph(vec![AdfNode::text("x")])]);
            let err = parse_fragment("---\ntype: jira\n---\n\nBody\n", false, product)
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("The new content is a whole JFM document"),
                "{err}"
            );
            let rule = parse_fragment("---\n\nAfter a rule.\n", false, product)
                .unwrap()
                .content;
            assert_eq!(rule[0].node_type, "rule");
        }
    }

    #[test]
    fn a_confluence_fragment_with_a_refused_attribute_is_refused() {
        let err = parse_fragment(
            "[x](https://example.com/a\u{7}b)",
            false,
            PatchProduct::Confluence,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("control character"), "{err}");
    }

    // ── A section read as new content ───────────────────────────────

    const SITE: &str = "https://example.atlassian.net";

    /// Page 12345 at version 3 with [`body`].
    fn current() -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: "Old".to_string(),
            body_adf: Some(body()),
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(3),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    /// A read of `heading` of [`current`] from [`SITE`].
    fn section_read(heading: &str) -> Fragment {
        let selector = SectionSelector {
            heading: heading.to_string(),
            level: None,
            occurrence: None,
        };
        let document =
            crate::atlassian::section_view::section_document(&current(), SITE, &selector).unwrap();
        parse_fragment(&document, false, PatchProduct::Confluence).unwrap()
    }

    fn replace_with(heading: &str, content: Vec<AdfNode>) -> PatchEdit {
        PatchEdit::ReplaceSection {
            section: SectionSelector {
                heading: heading.to_string(),
                level: None,
                occurrence: None,
            },
            content,
        }
    }

    fn unchecked() -> PatchChecks {
        PatchChecks {
            stale_read: None,
            on_changed_section: OnChangedSection::Refuse(None),
            expected_version: None,
            on_detach: OnDetach::Allow,
            on_unknown_media: OnUnknownMedia::Refuse(None),
            on_editor_draft: OnEditorDraft::Refuse(None),
        }
    }

    #[test]
    fn a_section_read_holds_the_edit_to_the_version_read() {
        let Fragment { content, read } = section_read("Install");
        let edit = replace_with("Install", content);
        let checks = hold_to_read(read.as_ref(), &current(), SITE, &edit, unchecked()).unwrap();
        assert_eq!(checks.expected_version, Some(3));
        // A version given takes its place.
        let given = PatchChecks {
            expected_version: Some(9),
            ..unchecked()
        };
        let checks = hold_to_read(read.as_ref(), &current(), SITE, &edit, given).unwrap();
        assert_eq!(checks.expected_version, Some(9));
        // New content that is no section read holds the edit to nothing.
        let checks = hold_to_read(None, &current(), SITE, &edit, unchecked()).unwrap();
        assert_eq!(checks.expected_version, None);
    }

    #[test]
    fn a_section_read_is_refused_elsewhere() {
        let Fragment { content, read } = section_read("Install");
        let source = SectionSource {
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
        };
        assert_eq!(read, Some(SectionRead::From(source.clone())));
        let edit = replace_with("Install", content.clone());
        let refused = |source: &SectionSource, current: &ContentItem, edit: &PatchEdit| {
            let read = SectionRead::From(source.clone());
            hold_to_read(Some(&read), current, SITE, edit, unchecked())
                .unwrap_err()
                .to_string()
        };

        let other = ContentItem {
            id: "999".to_string(),
            ..current()
        };
        let err = refused(&source, &other, &edit);
        assert!(
            err.starts_with(
                "The new content is a read of a section of page 12345, not of page 999"
            ),
            "{err}"
        );
        let elsewhere = SectionSource {
            instance: "https://other.atlassian.net".to_string(),
            ..source.clone()
        };
        let err = refused(&elsewhere, &current(), &edit);
        assert!(
            err.contains("page 12345 on https://other.atlassian.net, not of page 12345"),
            "{err}"
        );
        let issue = SectionSource {
            content_type: None,
            ..source.clone()
        };
        let err = refused(&issue, &current(), &edit);
        assert!(
            err.contains("a section of issue 12345, not of page"),
            "{err}"
        );

        let append = PatchEdit::AppendToSection {
            section: SectionSelector {
                heading: "Install".to_string(),
                level: None,
                occurrence: None,
            },
            content: content.clone(),
        };
        let err = refused(&source, &current(), &append);
        assert!(err.contains("appending it would repeat"), "{err}");

        // A read of another section would put its heading below this one's.
        let err = refused(&source, &current(), &replace_with("Usage", content.clone()));
        assert!(err.contains("a read of another section"), "{err}");
        // Without the line it was read at, the heading still has to match.
        let unplaced = SectionSource {
            at: None,
            ..source.clone()
        };
        let err = refused(&unplaced, &current(), &replace_with("Usage", content));
        assert!(err.contains("does not start with the heading"), "{err}");
        // The headings of that name are no longer those read.
        let regrown = SectionSource {
            at: source.at.clone().map(|at| ReadAt { matching: 2, ..at }),
            ..source
        };
        let err = refused(&regrown, &current(), &edit);
        assert!(
            err.starts_with("The headings named \"## Install\" in 12345 are not those"),
            "{err}"
        );
    }

    #[test]
    fn a_section_read_of_a_page_that_has_moved_on_is_left_to_the_version_conflict() {
        let Fragment { content, read } = section_read("Install");
        let moved = ContentItem {
            body_adf: Some(json!({"version": 1, "type": "doc", "content": []})),
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(4),
                parent_id: None,
                live_doc: false,
            },
            ..current()
        };
        let edit = replace_with("Install", content);
        let checks = hold_to_read(read.as_ref(), &moved, SITE, &edit, unchecked()).unwrap();
        assert_eq!(checks.expected_version, Some(3));
    }

    #[test]
    fn marked_content_without_frontmatter_is_not_appended_or_put_elsewhere() {
        let marked = SectionRead::Marked;
        let content = section_read("Install").content;
        let held =
            |edit: &PatchEdit| hold_to_read(Some(&marked), &current(), SITE, edit, unchecked());
        let checks = held(&replace_with("Install", content.clone())).unwrap();
        assert_eq!(checks.expected_version, None);
        assert!(held(&replace_with("Usage", content.clone())).is_err());
        assert!(held(&PatchEdit::AppendToSection {
            section: section("Install"),
            content,
        })
        .is_err());
    }

    #[test]
    fn a_section_read_with_no_id_or_site_is_taken_and_keys_match_in_any_case() {
        let current = ContentItem {
            id: "PROJ-1".to_string(),
            title: "S".to_string(),
            body_adf: Some(body()),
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
        };
        let find = PatchEdit::FindReplace {
            section: None,
            find: "a".to_string(),
            replace: "b".to_string(),
            matches: Matches::All,
        };
        for id in ["", "proj-1"] {
            let source = SectionSource {
                content_type: None,
                jira_target: JiraSectionTarget::Description,
                instance: String::new(),
                id: id.to_string(),
                version: None,
                at: None,
                digest: None,
            };
            let read = SectionRead::From(source);
            let checks = hold_to_read(Some(&read), &current, SITE, &find, unchecked()).unwrap();
            assert_eq!(checks.expected_version, None, "{id:?}");
        }
    }

    #[test]
    fn a_section_read_of_a_body_that_cannot_be_read_is_an_error() {
        let Fragment { content, read } = section_read("Install");
        for (body, wanted) in [
            (Some(json!(7)), "Failed to parse the current body of 12345"),
            (None, "are not those there were when the section was read"),
        ] {
            let broken = ContentItem {
                body_adf: body,
                ..current()
            };
            let err = hold_to_read(
                read.as_ref(),
                &broken,
                SITE,
                &replace_with("Install", content.clone()),
                unchecked(),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains(wanted), "{err}");
        }
    }

    #[test]
    fn a_section_read_of_a_live_doc_is_held_to_its_digest() {
        // Issue rust-works/jiraiya#736: the version stays as it was.
        const SITE: &str = "https://example.atlassian.net";
        let page = |live_doc: bool, body: serde_json::Value| ContentItem {
            id: "12345".to_string(),
            title: "Plan".to_string(),
            body_adf: Some(body),
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(1),
                parent_id: None,
                live_doc,
            },
        };
        let selector = SectionSelector {
            heading: "Install".to_string(),
            level: None,
            occurrence: None,
        };
        let body = crate::test_support::sectioned_body();
        let mut typed = body.clone();
        typed["content"][1]["content"][0]["text"] = serde_json::json!("Typed since.");
        let mut marked = body.clone();
        marked["content"][1]["content"][0]["marks"] = serde_json::json!([
            {"type": "annotation", "attrs": {"id": "m", "annotationType": "inlineComment"}}
        ]);
        let read = crate::atlassian::section_view::section_document(
            &page(true, body.clone()),
            SITE,
            &selector,
        )
        .unwrap();
        let without_digest = read
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("digest: "))
            .collect::<String>();
        assert_ne!(without_digest.len(), read.len(), "{read}");
        let stale = |document: &str, now: &ContentItem| {
            let fragment = parse_fragment(document, false, PatchProduct::Confluence).unwrap();
            let edit = PatchEdit::ReplaceSection {
                section: selector.clone(),
                content: fragment.content,
            };
            let checks = PatchChecks {
                expected_version: None,
                on_detach: OnDetach::Allow,
                on_unknown_media: OnUnknownMedia::Refuse(None),
                on_editor_draft: OnEditorDraft::Refuse(None),
                stale_read: None,
                on_changed_section: OnChangedSection::Refuse(None),
            };
            hold_to_read(fragment.read.as_ref(), now, SITE, &edit, checks)
                .unwrap()
                .stale_read
        };
        assert_eq!(stale(&read, &page(true, body.clone())), None);
        // A comment added since is no edit.
        assert_eq!(stale(&read, &page(true, marked)), None);
        assert_eq!(
            stale(&read, &page(true, typed.clone())),
            Some(StaleRead::Changed)
        );
        assert_eq!(
            stale(&without_digest, &page(true, body)),
            Some(StaleRead::Unchecked)
        );
        // A page has its version, and its read gives no digest.
        assert_eq!(stale(&without_digest, &page(false, typed)), None);
    }

    #[tokio::test]
    async fn jira_field_and_comment_patches_check_targets_marks_blank_comments_and_concurrent_edits(
    ) {
        use crate::atlassian::jira_api::{jira_content_item, JiraCommentApi, JiraFieldApi};

        let issue_item = jira_content_item("PROJ-1".to_string(), Some(body()));
        let field_target = JiraSectionTarget::Field {
            id: "customfield_10088".to_string(),
            name: Some("Acceptance Criteria".to_string()),
        };
        let comment_target = JiraSectionTarget::Comment {
            comment_id: "10010".to_string(),
        };
        let other_comment = JiraSectionTarget::Comment {
            comment_id: "10011".to_string(),
        };

        // Cross-target section reads on the same issue are refused.
        let desc_view = crate::atlassian::section_view::section_document(
            &issue_item,
            SITE,
            &section("Install"),
        )
        .unwrap();
        let field_view = crate::atlassian::section_view::section_document_for(
            &issue_item,
            SITE,
            &section("Install"),
            &field_target,
        )
        .unwrap();
        let comment_view = crate::atlassian::section_view::section_document_for(
            &issue_item,
            SITE,
            &section("Install"),
            &comment_target,
        )
        .unwrap();

        for (view, target, wanted) in [
            (
                &desc_view,
                &field_target,
                "section of the description of issue PROJ-1, not of field 'Acceptance Criteria' (customfield_10088) of issue PROJ-1",
            ),
            (
                &field_view,
                &JiraSectionTarget::Description,
                "section of field customfield_10088 of issue PROJ-1, not of the description of issue PROJ-1",
            ),
            (
                &comment_view,
                &other_comment,
                "section of comment 10010 on issue PROJ-1, not of comment 10011 on issue PROJ-1",
            ),
        ] {
            let frag = parse_fragment(view, false, PatchProduct::Jira).unwrap();
            let edit = replace_with("Install", frag.content);
            let err = hold_to_read_for(
                frag.read.as_ref(),
                &issue_item,
                target,
                SITE,
                &edit,
                unchecked(),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains(wanted), "{wanted} not in {err}");
        }

        // Unreadable body and heading-count mismatch name the field or comment.
        let frag = parse_fragment(&comment_view, false, PatchProduct::Jira).unwrap();
        let edit = replace_with("Install", frag.content.clone());
        let broken = jira_content_item("PROJ-1".to_string(), Some(json!(5)));
        let err = hold_to_read_for(
            frag.read.as_ref(),
            &broken,
            &comment_target,
            SITE,
            &edit,
            unchecked(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Failed to parse the current body of comment 10010 on PROJ-1"
        );

        let empty_item = jira_content_item("PROJ-1".to_string(), None);
        let err = hold_to_read_for(
            frag.read.as_ref(),
            &empty_item,
            &comment_target,
            SITE,
            &edit,
            unchecked(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("The headings named \"## Install\" in comment 10010 on PROJ-1"),
            "{err}"
        );

        // Blank comment body produced by find/replace is refused in plan_patch.
        let server = MockServer::start().await;
        let client = || AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap();
        let comment_api = JiraCommentApi::new(client(), "10010".to_string());
        let one_line = jira_content_item(
            "PROJ-1".to_string(),
            Some(json!({"version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "remove me"}]}
            ]})),
        );
        let blank_edit = PatchEdit::FindReplace {
            section: None,
            find: "remove me".to_string(),
            replace: String::new(),
            matches: Matches::Only,
        };
        let err = plan_patch(&comment_api, &one_line, &blank_edit, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("The comment body from the edit is blank"),
            "{err}"
        );

        // Mark refusals on a rich-text field name the field.
        let field_api = JiraFieldApi::new(
            client(),
            "customfield_10088".to_string(),
            "Acceptance Criteria".to_string(),
        );
        let wide_rule = parse_fragment("***\n{breakout=wide}\n", false, PatchProduct::Jira)
            .unwrap()
            .content;
        let bad_edit = replace_with("Install", wide_rule.clone());
        let err = format!(
            "{:#}",
            plan_patch(&field_api, &issue_item, &bad_edit, REFUSE)
                .await
                .unwrap_err()
        );
        assert!(
            err.starts_with("Field 'Acceptance Criteria' (customfield_10088) cannot be sent"),
            "{err}"
        );

        // Concurrent modification before `send_patch` names the field or comment.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-1",
                "fields": {"customfield_10088": {"version": 1, "type": "doc", "content": []}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10010",
                "body": {"version": 1, "type": "doc", "content": []}
            })))
            .mount(&server)
            .await;

        let ok_edit = PatchEdit::FindReplace {
            section: None,
            find: "Run".to_string(),
            replace: "Build".to_string(),
            matches: Matches::Only,
        };
        let field_plan = plan_patch(&field_api, &issue_item, &ok_edit, REFUSE)
            .await
            .unwrap();
        let err = send_patch(&field_api, &field_plan)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Field 'Acceptance Criteria' (customfield_10088) of PROJ-1 changed while the edit was \
             being made. Nothing was written: make the edit again"
        );

        let comment_plan = plan_patch(&comment_api, &issue_item, &ok_edit, REFUSE)
            .await
            .unwrap();
        let err = send_patch(&comment_api, &comment_plan)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Comment 10010 on PROJ-1 changed while the edit was being made. Nothing was written: \
             make the edit again"
        );
    }
}
