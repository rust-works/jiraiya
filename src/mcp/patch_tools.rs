//! MCP tools for in-place section and find/replace edits.
//!
//! Serves `confluence_patch`, `confluence_blog_patch`, `jira_patch` and
//! `jira_comment_patch` (rust-works/jiraiya#444, rust-works/jiraiya#534).

use std::path::PathBuf;

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf_patch::{Matches, PatchEdit, SectionSelector};
use crate::atlassian::api::UpdateOutcome;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::confluence_api::{ConfluenceApi, PATCH_MCP};
use crate::atlassian::confluence_media::OnUnknownMedia;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::confluence_write::{
    check_version_message, no_new_version_message, unrecorded_message_note,
};
use crate::atlassian::content_patch::{
    embed_patch_images, hold_to_read, hold_to_read_for, parse_fragment, plan_patch, send_patch,
    EmbeddedPatch, Fragment, OnChangedSection, PatchChecks, PatchImages, PatchPlan, PatchProduct,
};
use crate::atlassian::custom_fields::resolve_rich_text_edit_field;
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::OnDetach;
use crate::atlassian::jira_api::{JiraApi, JiraCommentApi, JiraFieldApi};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::media_embed::{
    AttachmentStore, ConfluenceAttachmentStore, JiraAttachmentStore,
};
use crate::atlassian::section_view::{JiraSectionTarget, SectionRead};
use crate::cli::atlassian::format::ContentFormat;
use crate::cli::atlassian::helpers::create_client;

use super::confluence_tools::{on_editor_draft, parse_format};
use super::content_input::resolve_content_input;
use super::error::tool_error;
use super::local_path::resolve_local_path;
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result};
use super::warnings_yaml::{prepend_warnings_key, warnings_key_len};

/// Parameters for the `confluence_patch` and `confluence_blog_patch` tools.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePatchParams {
    /// Confluence page ID (a blog post's ID for `confluence_blog_patch`).
    pub id: String,
    /// The edit to make.
    #[serde(flatten)]
    pub edit: PatchEditParams,
    /// The version of the page the edit is based on, as the read showed it.
    /// The edit is refused, with a version conflict, when the page is at
    /// another version. Whether or not it is given, the edit is written only
    /// if the page has not changed since the tool read it.
    #[serde(default)]
    pub version: Option<u32>,
    /// Makes an edit that drops the `annotation-id` span of an open inline
    /// comment, detaching the comment from the text: it stays open but
    /// highlights nothing. Without it such an edit (and its dry run) is
    /// refused, naming the comments. Defaults to `false`.
    #[serde(default)]
    pub detach_comments: bool,
    /// Makes an edit of a page holding media whose attachment Confluence
    /// cannot find (`id=UNKNOWN_MEDIA_ID`, as for an attachment in the
    /// trash), which Confluence stores as `UNKNOWN_ATTACHMENT`, unlinking them
    /// for good. Unchanged media already on the page keeps its original
    /// `ri:attachment` from storage format without this parameter; any other
    /// unknown media is refused without it. Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// Makes an edit even though the page's draft in the Confluence editor
    /// differs from the page, discarding unpublished changes it may hold.
    /// Without it such an edit (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// A message to store with the new version, which `confluence_history`
    /// shows. Nothing is sent, the message included, when the edit leaves the
    /// body as it is. Cannot be blank. A draft keeps no message.
    #[serde(default)]
    pub version_message: Option<String>,
}

/// Parameters for the `jira_patch` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct JiraPatchParams {
    /// JIRA issue key (e.g. `PROJ-123`).
    pub key: String,
    /// Rich-text field to edit instead of the description, by field ID
    /// (e.g. `customfield_10088`) or display name on the edit screen
    /// (e.g. `"Acceptance Criteria"`, `"Environment"`). Omit to edit the
    /// issue's description.
    #[serde(default)]
    pub field: Option<String>,
    /// The edit to make.
    #[serde(flatten)]
    pub edit: PatchEditParams,
    /// Replaces a section with a read of it, passed as `content`, even though
    /// the section has changed since it was read, discarding what was changed.
    /// Without it such an edit (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub overwrite_changed_section: bool,
}

/// Parameters for the `jira_comment_patch` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct JiraCommentPatchParams {
    /// JIRA issue key (e.g. `PROJ-123`).
    pub key: String,
    /// Comment ID to edit (e.g. `"10010"`, from `jira_comment` with
    /// `action = "list"`).
    pub comment_id: String,
    /// The edit to make.
    #[serde(flatten)]
    pub edit: PatchEditParams,
    /// Replaces a section with a read of it, passed as `content`, even though
    /// the section has changed since it was read, discarding what was changed.
    /// Without it such an edit (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub overwrite_changed_section: bool,
}

/// Which section a read tool returns, when not the whole body
/// (rust-works/jiraiya#533).
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct SectionReadParams {
    /// Return only the section under this heading, given as a read shows it or
    /// as plain text (a leading `##` gives its level): the heading and what
    /// follows it, up to the next heading of its level or higher in the same
    /// container, as the `*_patch` tools take a section. A missing or
    /// ambiguous heading is refused, listing the candidates. The result is a
    /// JFM document marked as one section: a write refuses it, and a `*_patch`
    /// tool of the same heading takes it back, edited, as `content`. Not with
    /// `format: "adf"`.
    #[serde(default)]
    pub section: Option<String>,
    /// The level of the section's heading, 1 to 6, to choose among headings
    /// of the same text.
    #[serde(default)]
    pub level: Option<u8>,
    /// Which of the headings that match to take, counting from 1 in document
    /// order. Without it, more than one match is refused.
    #[serde(default)]
    pub occurrence: Option<usize>,
}

impl SectionReadParams {
    /// The section asked for, if one is.
    pub(super) fn selector(&self) -> Result<Option<SectionSelector>> {
        let Some(heading) = &self.section else {
            if self.level.is_some() || self.occurrence.is_some() {
                anyhow::bail!(
                    "`level` and `occurrence` choose among headings: they go with `section`"
                );
            }
            return Ok(None);
        };
        Ok(Some(SectionSelector {
            heading: heading.clone(),
            level: self.level,
            occurrence: self.occurrence,
        }))
    }
}

/// The refusal of `format: "adf"` with `section`.
pub(super) const SECTION_NOT_ADF: &str = "`section` returns JFM only: the ADF of one section \
     would be taken by a write as the whole body. Leave out `format`";

/// The edit a patch tool makes.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct PatchEditParams {
    /// The heading of the section to edit, as the read shows it (a leading
    /// `##` gives its level) or as plain text. The section is the heading and
    /// what follows it, up to the next heading of its level or higher in the
    /// same container (the body, a layout column, an expand, a panel or a
    /// table cell). Its body is replaced and the heading kept. With `find`, it
    /// limits the search to the section's body. Required without `find`.
    #[serde(default)]
    pub section: Option<String>,
    /// The level of the section's heading, 1 to 6, to choose among headings
    /// of the same text.
    #[serde(default)]
    pub level: Option<u8>,
    /// Which of the headings that match to take, counting from 1 in document
    /// order. Without it, more than one match is refused, listing them.
    #[serde(default)]
    pub occurrence: Option<usize>,
    /// Adds `content` at the end of the section, after any subsections,
    /// instead of replacing its body. Defaults to `false`.
    #[serde(default)]
    pub append: bool,
    /// The section's new body (or the blocks to append), supplied inline:
    /// JFM markdown without frontmatter, the section as a read with
    /// `section` returns it (frontmatter and all, edited), or with
    /// `format: "adf"` an ADF document whose blocks are the content. A copy of the section's heading
    /// at its top is dropped, and empty content is refused. Mutually exclusive
    /// with `content_path`; one of the two is required with `section` unless
    /// `find` is given.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads `content` from instead. A relative
    /// path resolves against the MCP server's working directory and a leading
    /// `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Format of `content`: `"jfm"` (default) or `"adf"`.
    #[serde(default)]
    pub format: Option<String>,
    /// Replaces this text instead of a section's body. The match is literal
    /// and case-sensitive, in the text of the body (code included; not link
    /// targets, alt text or macro parameters), and must lie within one run of
    /// formatting. Requires `replace`.
    #[serde(default)]
    pub find: Option<String>,
    /// The text that replaces `find`, keeping the formatting of the text it
    /// replaces. An empty string deletes the match.
    #[serde(default)]
    pub replace: Option<String>,
    /// Replaces every match of `find`. Without it or `nth`, more than one
    /// match is refused, listing them. Defaults to `false`.
    #[serde(default)]
    pub all: bool,
    /// Replaces only match N of `find`, counting from 1 in document order.
    #[serde(default)]
    pub nth: Option<usize>,
    /// Uploads the images a local path names in JFM `content` (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file) as
    /// attachments of the page or issue and embeds them, reusing an attachment
    /// of the same name and size. Only an image file (by extension) inside
    /// that file's directory is uploaded, so inline `content` embeds no local
    /// image. `![alt](attachment:<id or filename>)` is embedded either way.
    /// With `dry_run` nothing is uploaded. Not with `find`. Defaults to
    /// `false`.
    #[serde(default)]
    pub upload_images: bool,
    /// When true, read the content, make the edit's checks, and return the
    /// section or matches it applies to and the change as a diff, without
    /// writing. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// The edit a patch tool's parameters ask for.
#[derive(Debug)]
struct AskedEdit {
    edit: PatchEdit,
    /// Where its new content was read from, when that is a section read.
    read: Option<SectionRead>,
    /// The new content as it was given, when it is JFM, whose images are
    /// still to be embedded.
    jfm: Option<String>,
}

impl PatchEditParams {
    /// The edit asked for, reading `content_path` when given.
    fn edit(&self, product: PatchProduct) -> Result<AskedEdit> {
        let section = self.section.as_ref().map(|heading| SectionSelector {
            heading: heading.clone(),
            level: self.level,
            occurrence: self.occurrence,
        });
        let content = resolve_content_input(
            self.content.as_deref(),
            self.content_path.as_deref(),
            "content",
        )?;
        if self.section.is_none() && (self.level.is_some() || self.occurrence.is_some()) {
            anyhow::bail!("`level` and `occurrence` choose among headings: they go with `section`");
        }
        if let Some(find) = &self.find {
            if self.format.is_some() {
                anyhow::bail!("`format` is the format of `content`, which `find` does not take");
            }
            if self.upload_images {
                anyhow::bail!("`upload_images` goes with `content`, which `find` does not take");
            }
            if content.is_some() || self.append {
                anyhow::bail!(
                    "`find` replaces text; it takes no `content` or `append`. Give `section` and \
                     `content` to replace a section's body instead"
                );
            }
            let Some(replace) = &self.replace else {
                anyhow::bail!("`find` needs `replace`, the text to put in its place");
            };
            if self.all && self.nth.is_some() {
                anyhow::bail!("Give `all` or `nth`, not both");
            }
            let matches = match (self.all, self.nth) {
                (true, _) => Matches::All,
                (false, Some(n)) => Matches::Nth(n),
                (false, None) => Matches::Only,
            };
            let edit = PatchEdit::FindReplace {
                section,
                find: find.clone(),
                replace: replace.clone(),
                matches,
            };
            return Ok(AskedEdit {
                edit,
                read: None,
                jfm: None,
            });
        }
        if self.replace.is_some() || self.all || self.nth.is_some() {
            anyhow::bail!("`replace`, `all` and `nth` go with `find`");
        }
        let Some(section) = section else {
            anyhow::bail!(
                "Name the section to edit with `section` (and its new `content`), or the text to \
                 replace with `find` and `replace`"
            );
        };
        let Some(content) = content else {
            anyhow::bail!("Provide the section's new body as `content` or `content_path`");
        };
        let adf = matches!(parse_format(self.format.as_deref())?, ContentFormat::Adf);
        let Fragment {
            content: blocks,
            read,
        } = parse_fragment(&content, adf, product)?;
        let edit = if self.append {
            PatchEdit::AppendToSection {
                section,
                content: blocks,
            }
        } else {
            PatchEdit::ReplaceSection {
                section,
                content: blocks,
            }
        };
        Ok(AskedEdit {
            edit,
            read,
            jfm: (!adf).then_some(content),
        })
    }

    /// `content_path` resolved, against whose directory a relative image path
    /// resolves.
    fn image_base_file(&self) -> Result<Option<PathBuf>> {
        self.content_path
            .as_deref()
            .map(|path| resolve_local_path(path, "content_path"))
            .transpose()
    }
}

/// What a patch tool returns.
#[derive(Debug, Serialize)]
struct PatchReport<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dry_run: bool,
    updated: bool,
    /// Set when the edit leaves the body as it is, so that nothing is sent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unchanged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    /// The first key the response cap may cut (see [`patch_result`]).
    edit: &'a str,
    target: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    matches: Option<usize>,
    /// The message of the version the edit makes.
    #[serde(skip_serializing_if = "Option::is_none")]
    version_message: Option<&'a str>,
    diff: &'a str,
}

/// Renders `plan`, sent or not, as the tool's YAML reply. `kept` is the
/// version the `noun` edited is still at when Confluence accepted the edit but
/// made no new one, and `message` that of the version it makes.
fn report(
    plan: &PatchPlan,
    noun: &str,
    jira_target: &JiraSectionTarget,
    dry_run: bool,
    outcome: UpdateOutcome,
    message: Option<&str>,
) -> Result<String> {
    let kept = outcome.kept();
    let (id, key, field) = match jira_target {
        JiraSectionTarget::Comment { comment_id } => {
            (comment_id.as_str(), Some(plan.id.as_str()), None)
        }
        JiraSectionTarget::Field { id: field_id, .. } => {
            (plan.id.as_str(), None, Some(field_id.as_str()))
        }
        JiraSectionTarget::Description => (plan.id.as_str(), None, None),
    };
    let yaml = serde_norway::to_string(&PatchReport {
        id,
        key,
        field,
        dry_run,
        updated: !dry_run && !plan.unchanged && kept.is_none(),
        unchanged: plan.unchanged,
        version: if plan.unchanged {
            plan.base_version
        } else if dry_run {
            plan.next_version
        } else {
            match outcome {
                UpdateOutcome::NewVersion(version) | UpdateOutcome::KeptVersion(version) => {
                    Some(version)
                }
                // A draft's write makes no version, so it stays where it was.
                UpdateOutcome::Unreported => plan
                    .next_version
                    .filter(|next| Some(*next) == plan.base_version),
            }
        },
        edit: &plan.summary,
        target: &plan.target,
        matches: plan.matches,
        version_message: message.filter(|_| !plan.unchanged && kept.is_none()),
        diff: &plan.diff,
    })
    .context("Failed to serialize the edit as YAML")?;
    let mut warnings = plan.warnings.clone();
    let unrecorded = unrecorded_message_note(message);
    warnings.extend(kept.map(|version| {
        let kept = no_new_version_message(noun, &plan.id, version);
        if unrecorded.is_empty() {
            kept
        } else {
            format!("{kept}.{unrecorded}")
        }
    }));
    if plan.unchanged && !unrecorded.is_empty() {
        warnings.push(unrecorded.trim_start().to_string());
    }
    Ok(prepend_warnings_key(&warnings, yaml))
}

/// The answer of a patch tool, `yaml` as [`report`] renders it. A dry run's is
/// capped as any answer is. Otherwise the cap never cuts what was written, `id`
/// to `version`: it cuts the warnings before that, and the account of the edit
/// after it, which grows with the matches and the change.
fn patch_result(dry_run: bool, yaml: String) -> CallToolResult {
    if dry_run {
        return build_truncated_result(yaml);
    }
    let start = warnings_key_len(&yaml);
    // `report` writes the `edit` key after them, always.
    let end = yaml[start..]
        .find("\nedit:")
        .map_or(yaml.len(), |at| start + at + 1);
    build_record_result(yaml, start..end)
}

/// Embeds the images of `asked`'s new content from the attachments of `store`
/// ([`embed_patch_images`]), plans the edit of the item `api` reads as
/// `current`, and sends it unless `params.dry_run`. `hold` gives the checks of
/// the content as read.
async fn run<S: AttachmentStore>(
    api: &dyn AtlassianApi,
    store: &S,
    current: ContentItem,
    asked: AskedEdit,
    hold: &(dyn Fn(&ContentItem, &PatchEdit) -> Result<PatchChecks> + Sync),
    params: &PatchEditParams,
) -> Result<String> {
    let dry_run = params.dry_run;
    let jfm = asked.jfm.as_deref().unwrap_or_default();
    let mut images = PatchImages {
        input: jfm,
        body_path: None,
        upload_images: params.upload_images,
        dry_run,
        approve_uploads: None,
    };
    let body_path = if images.wanted() {
        params.image_base_file()?
    } else {
        None
    };
    images.body_path = body_path.as_deref();
    let EmbeddedPatch {
        current,
        edit,
        checks,
        ..
    } = embed_patch_images(api, store, current, asked.edit, hold, images).await?;
    let plan = plan_patch(api, &current, &edit, checks).await?;
    let outcome = if dry_run {
        UpdateOutcome::Unreported
    } else {
        send_patch(api, &plan).await?
    };
    let noun = match &current.metadata {
        ContentMetadata::Confluence { content_type, .. } => content_type.noun(),
        ContentMetadata::Jira { .. } => "issue",
    };
    let jira_target = api.jira_target();
    report(
        &plan,
        noun,
        &jira_target,
        dry_run,
        outcome,
        api.version_message(),
    )
}

/// Edits the page or blog post `params.id`.
pub(super) async fn patch_confluence(
    content_type: ConfluenceContentType,
    params: &ConfluencePatchParams,
) -> Result<String> {
    check_version_message(params.version_message.as_deref())?;
    let asked = params.edit.edit(PatchProduct::Confluence)?;
    let read = asked.read.clone();
    let checks = PatchChecks {
        expected_version: params.version,
        on_detach: if params.detach_comments {
            OnDetach::Allow
        } else {
            OnDetach::Refuse(Some("set `detach_comments: true`"))
        },
        on_unknown_media: if params.unlink_media {
            OnUnknownMedia::Unlink
        } else {
            OnUnknownMedia::Refuse(Some("set `unlink_media: true`"))
        },
        on_editor_draft: on_editor_draft(params.overwrite_editor_draft),
        // A page has its version, and a changed section of a live doc is not
        // replaced.
        stale_read: None,
        on_changed_section: OnChangedSection::Refuse(None),
    };
    let (client, instance_url) = create_client()?;
    let confluence = ConfluenceApi::new(client);
    let api = confluence
        .content(content_type)
        .with_version_message(params.version_message.clone());
    let current = confluence
        .hint_content_type(
            api.get_content(&params.id).await,
            content_type,
            &params.id,
            PATCH_MCP,
        )
        .await?;
    let store = ConfluenceAttachmentStore::new(&confluence, &params.id).of_type(content_type);
    run(
        &api,
        &store,
        current,
        asked,
        &|current: &ContentItem, edit: &PatchEdit| {
            hold_to_read(read.as_ref(), current, &instance_url, edit, checks)
        },
        &params.edit,
    )
    .await
}

fn jira_patch_checks(overwrite_changed_section: bool) -> PatchChecks {
    PatchChecks {
        expected_version: None,
        on_detach: OnDetach::Allow,
        on_unknown_media: OnUnknownMedia::Refuse(None),
        on_editor_draft: OnEditorDraft::Refuse(None),
        stale_read: None,
        on_changed_section: if overwrite_changed_section {
            OnChangedSection::Overwrite
        } else {
            OnChangedSection::Refuse(Some("set `overwrite_changed_section: true`"))
        },
    }
}

/// Edits the description or `params.field` of the issue `params.key`.
pub(super) async fn patch_jira(params: &JiraPatchParams) -> Result<String> {
    let asked = params.edit.edit(PatchProduct::Jira)?;
    let read = asked.read.clone();
    if params.overwrite_changed_section && !matches!(asked.edit, PatchEdit::ReplaceSection { .. }) {
        anyhow::bail!(
            "`overwrite_changed_section` goes with a replace of a section: not with `find` or \
             `append`"
        );
    }
    let (client, instance_url) = create_client()?;
    let checks = jira_patch_checks(params.overwrite_changed_section);
    if let Some(field_arg) = &params.field {
        client.require_jira_cloud("Editing a Jira rich-text field", ServerDcGap::RichText)?;
        let editmeta = client.get_editmeta(&params.key).await?;
        let (field_id, field_name) = resolve_rich_text_edit_field(&editmeta, field_arg, "`field`")?;
        let api = JiraFieldApi::new(client, field_id, field_name);
        let current = api.get_content(&params.key).await?;
        let target = api.jira_target();
        let store = JiraAttachmentStore::new(api.client(), &params.key);
        return run(
            &api,
            &store,
            current,
            asked,
            &|current: &ContentItem, edit: &PatchEdit| {
                hold_to_read_for(read.as_ref(), current, &target, &instance_url, edit, checks)
            },
            &params.edit,
        )
        .await;
    }
    client.require_jira_cloud("Editing a Jira issue's description", ServerDcGap::RichText)?;
    let api = JiraApi::new(client);
    let current = api.get_content(&params.key).await?;
    let target = api.jira_target();
    let store = JiraAttachmentStore::new(api.client(), &params.key);
    run(
        &api,
        &store,
        current,
        asked,
        &|current: &ContentItem, edit: &PatchEdit| {
            hold_to_read_for(read.as_ref(), current, &target, &instance_url, edit, checks)
        },
        &params.edit,
    )
    .await
}

/// Edits comment `params.comment_id` on issue `params.key`.
pub(super) async fn patch_jira_comment(params: &JiraCommentPatchParams) -> Result<String> {
    let asked = params.edit.edit(PatchProduct::Jira)?;
    let read = asked.read.clone();
    if params.overwrite_changed_section && !matches!(asked.edit, PatchEdit::ReplaceSection { .. }) {
        anyhow::bail!(
            "`overwrite_changed_section` goes with a replace of a section: not with `find` or \
             `append`"
        );
    }
    let (client, instance_url) = create_client()?;
    client.require_jira_cloud("Editing a Jira comment", ServerDcGap::RichText)?;
    let api = JiraCommentApi::new(client, params.comment_id.clone());
    let current = api.get_content(&params.key).await?;
    let target = api.jira_target();
    let store = JiraAttachmentStore::new(api.client(), &params.key);
    let checks = jira_patch_checks(params.overwrite_changed_section);
    run(
        &api,
        &store,
        current,
        asked,
        &|current: &ContentItem, edit: &PatchEdit| {
            hold_to_read_for(read.as_ref(), current, &target, &instance_url, edit, checks)
        },
        &params.edit,
    )
    .await
}

#[allow(missing_docs)] // #[tool_router] generates a pub `patch_tool_router` fn.
#[tool_router(router = patch_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: edit one section of a Confluence page.
    #[tool(
        description = "Edit one part of an EXISTING Confluence page (`id`) in place, without \
                       sending the whole body: replace the body of the section under a heading \
                       (`section` + `content`), add to its end (`append: true`), or replace \
                       text (`find` + `replace`, optionally within `section`). Everything \
                       outside the edited part is written back exactly as it is in ADF: \
                       inline-comment highlights, macros, `localId`s. The heading itself is \
                       kept. A heading is matched by its text as `confluence_read` shows it or \
                       as plain text; an ambiguous or missing one is refused, listing the \
                       candidates (`level`/`occurrence` choose). `find` must match exactly one \
                       run of text unless `all: true` or `nth` is given, and is refused when it \
                       crosses formatting. New content reusing a `localId` or `annotation-id` \
                       held elsewhere on the page is refused. The edit is written only if the \
                       page has not changed since it was read (and `version`, if given, is \
                       refused on mismatch: read again and reapply). A live doc can be edited \
                       without a new version, so a section read of one gives a `digest`: keep \
                       it, and a replace is refused once the section differs. Dropping the highlight \
                       of an open inline comment is refused unless `detach_comments: true`, \
                       unchanged media on the page whose attachment Confluence cannot find \
                       keeps its original `ri:attachment` from storage format while any other \
                       unknown media is refused unless `unlink_media: true`, and a \
                       published page whose draft in the Confluence editor differs from it, and \
                       may hold unpublished changes, is refused unless \
                       `overwrite_editor_draft: true` (ask the user first). \
                       `version_message` is stored with the new version. \
                       `![alt](attachment:<id or filename>)` in `content` embeds that \
                       attachment of the page, and `upload_images: true` uploads and embeds \
                       images given by a path relative to the `content_path` file, checking \
                       the edit first. \
                       Returns YAML: the edit, its `target` (heading, level, container and \
                       blocks, or the matches), `matches`, the new `version` (left out when \
                       Confluence does not name it) and a JFM `diff`. \
                       An edit that leaves the body as it is sends nothing, and returns \
                       `updated: false`, `unchanged: true` and the current `version`. When \
                       Confluence accepts an edit but makes no new version, the reply has \
                       `updated: false`, the `version` it is still at and a warning. \
                       Set `dry_run: true` to see that without writing. To see a section \
                       first, `confluence_read` with `section`; its result, edited, can be \
                       passed as `content`, and then `version` defaults to the version \
                       read. Use \
                       `confluence_blog_patch` for a blog post and `confluence_write` to \
                       replace a whole body. Mirrors `jiraiya confluence patch --force` (and \
                       `--dry-run`).",
        annotations(
            title = "Edit Confluence page section",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_patch(
        &self,
        Parameters(params): Parameters<ConfluencePatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = patch_confluence(ConfluenceContentType::Page, &params)
            .await
            .map_err(tool_error)?;
        Ok(patch_result(params.edit.dry_run, text))
    }

    /// Tool: edit one section of a Confluence blog post.
    #[tool(
        description = "Edit one part of an EXISTING Confluence blog post (`id`) in place, as \
                       `confluence_patch` edits a page: replace the body of the section under \
                       a heading (`section` + `content`), add to its end (`append: true`), or \
                       replace text (`find` + `replace`). Everything outside the edited part is \
                       written back exactly as it is in ADF, inline-comment highlights \
                       included; the same checks apply (`version`, `detach_comments`, \
                       `unlink_media`, `overwrite_editor_draft`, `dry_run`, and \
                       `version_message`, stored with the new version), and \
                       `attachment:` images and `upload_images` are as there, with the \
                       blog post's attachments. Returns the same YAML. Use `confluence_patch` for a page. \
                       Mirrors `jiraiya confluence blog patch --force` (and `--dry-run`).",
        annotations(
            title = "Edit Confluence blog post section",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_patch(
        &self,
        Parameters(params): Parameters<ConfluencePatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = patch_confluence(ConfluenceContentType::BlogPost, &params)
            .await
            .map_err(tool_error)?;
        Ok(patch_result(params.edit.dry_run, text))
    }

    /// Tool: edit one section of a JIRA issue's description or rich-text field.
    #[tool(
        description = "Edit one part of a JIRA issue's description or rich-text field (`key`, \
                       e.g. `PROJ-123`) in place, without sending the whole body: replace the \
                       body of the section under a heading (`section` + `content`), add to its \
                       end (`append: true`), or replace text (`find` + `replace`, optionally \
                       within `section`), with the matching rules of `confluence_patch`. Omit \
                       `field` to edit `description`; pass `field` (a field ID such as \
                       `customfield_10088` or a display name on the edit screen such as \
                       `\"Acceptance Criteria\"` or `\"Environment\"`) to edit that rich-text \
                       field instead. The rest of the ADF is written back exactly as it is, and \
                       only the edited field (`description` or `field`) is sent. JIRA has no \
                       version lock, so the target body is read again just before the update and \
                       the edit refused if it changed meanwhile. A section read by `jira_read` \
                       with `section` (and `field` for a field), edited, can be passed as \
                       `content`; replacing the section with it is refused if the section has \
                       changed since it was read, unless `overwrite_changed_section: true` \
                       (ask the user first), and warns when the read gives no `digest` to \
                       tell. `![alt](attachment:<id or filename>)` in `content` embeds that \
                       attachment of the issue, and `upload_images: true` uploads and embeds \
                       images given by a path relative to the `content_path` file, checking \
                       the edit first. Returns YAML: `id` (and `field` when set), `edit`, `target`, \
                       `matches` and a JFM `diff`. An edit that leaves the body as it is sends \
                       nothing, and returns `updated: false` and `unchanged: true`. Set \
                       `dry_run: true` to see that without writing. Use `jira_write` or \
                       `jira_edit` to replace a whole description or field, and \
                       `jira_comment_patch` for a comment body. Mirrors `jiraiya jira patch \
                       --force` (and `--dry-run`).",
        annotations(
            title = "Edit Jira description or rich-text field section",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_patch(
        &self,
        Parameters(params): Parameters<JiraPatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = patch_jira(&params).await.map_err(tool_error)?;
        Ok(patch_result(params.edit.dry_run, text))
    }

    /// Tool: edit one section of a JIRA issue comment's body.
    #[tool(
        description = "Edit one part of an existing JIRA issue comment (`key` + `comment_id`, \
                       e.g. `PROJ-123` and `\"10010\"` from `jira_comment` with \
                       `action = \"list\"`) in place, without rewriting the whole comment: \
                       replace the body of the section under a heading (`section` + `content`), \
                       add to its end (`append: true`), or replace text (`find` + `replace`, \
                       optionally within `section`), with the matching rules of `jira_patch`. \
                       Everything outside the edited part is written back as it is in ADF, and \
                       the comment's visibility restriction is kept as it is. An edit that \
                       leaves the comment body blank is refused before anything is sent. The \
                       comment is read again just before the update and the edit refused if its \
                       body changed meanwhile. A section read by `jira_comment_read` with \
                       `section`, edited, can be passed as `content`; replacing the section with \
                       it is refused if the section has changed since it was read, unless \
                       `overwrite_changed_section: true` (ask the user first). `attachment:` \
                       images and `upload_images` are as for `jira_patch`, with the issue's \
                       attachments. Returns YAML: \
                       `id` (comment ID), `key` (issue key), `edit`, `target`, `matches` and a \
                       JFM `diff` (`updated: false` and `unchanged: true` when nothing \
                       changed). Set `dry_run: true` to preview the diff without writing. Use \
                       `jira_comment_edit` to replace the whole comment body or change its \
                       `visibility`, and `jira_patch` for an issue's description or rich-text \
                       field. Mirrors `jiraiya jira comment patch --force` (and `--dry-run`).",
        annotations(
            title = "Edit Jira comment section",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_comment_patch(
        &self,
        Parameters(params): Parameters<JiraCommentPatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = patch_jira_comment(&params).await.map_err(tool_error)?;
        Ok(patch_result(params.edit.dry_run, text))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
    use crate::mcp::warnings_yaml::parse_with_warnings;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::{
        mount_sectioned_content, mount_sectioned_issue, put_bodies, sectioned_body,
    };

    fn text(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

    fn section_edit(content: &str) -> PatchEditParams {
        PatchEditParams {
            section: Some("Install".to_string()),
            content: Some(content.to_string()),
            ..PatchEditParams::default()
        }
    }

    fn find(find: &str, replace: &str) -> PatchEditParams {
        PatchEditParams {
            find: Some(find.to_string()),
            replace: Some(replace.to_string()),
            ..PatchEditParams::default()
        }
    }

    #[test]
    fn the_edit_parameters_must_name_one_edit() {
        let cases = [
            (
                PatchEditParams {
                    content: Some("x".to_string()),
                    ..find("a", "b")
                },
                "`find` replaces text; it takes no `content` or `append`",
            ),
            (
                PatchEditParams {
                    replace: None,
                    ..find("a", "b")
                },
                "`find` needs `replace`",
            ),
            (
                PatchEditParams {
                    all: true,
                    nth: Some(1),
                    ..find("a", "b")
                },
                "Give `all` or `nth`, not both",
            ),
            (
                PatchEditParams {
                    all: true,
                    ..section_edit("x")
                },
                "`replace`, `all` and `nth` go with `find`",
            ),
            (
                PatchEditParams {
                    upload_images: true,
                    ..find("a", "b")
                },
                "`upload_images` goes with `content`",
            ),
            (PatchEditParams::default(), "Name the section to edit"),
            (
                PatchEditParams {
                    level: Some(2),
                    ..find("a", "b")
                },
                "they go with `section`",
            ),
            (
                PatchEditParams {
                    format: Some("jfm".to_string()),
                    ..find("a", "b")
                },
                "which `find` does not take",
            ),
            (
                PatchEditParams {
                    content: None,
                    ..section_edit("x")
                },
                "Provide the section's new body",
            ),
            (
                PatchEditParams {
                    format: Some("html".to_string()),
                    ..section_edit("x")
                },
                "Invalid format",
            ),
            (
                PatchEditParams {
                    content_path: Some("/nonexistent".to_string()),
                    ..section_edit("x")
                },
                "not both",
            ),
        ];
        for (params, wanted) in cases {
            let err = params
                .edit(PatchProduct::Confluence)
                .unwrap_err()
                .to_string();
            assert!(err.contains(wanted), "{err}");
        }
    }

    #[test]
    fn the_edit_parameters_build_each_edit() {
        let edit = PatchEditParams {
            append: true,
            level: Some(2),
            occurrence: Some(1),
            ..section_edit("More.")
        }
        .edit(PatchProduct::Jira)
        .unwrap()
        .edit;
        let wanted = SectionSelector {
            heading: "Install".to_string(),
            level: Some(2),
            occurrence: Some(1),
        };
        assert!(
            matches!(&edit, PatchEdit::AppendToSection { section, content }
                if *section == wanted && content.len() == 1),
            "{edit:?}"
        );
        for (all, nth, matches) in [
            (true, None, Matches::All),
            (false, Some(2), Matches::Nth(2)),
            (false, None, Matches::Only),
        ] {
            let edit = PatchEditParams {
                all,
                nth,
                ..find("a", "b")
            }
            .edit(PatchProduct::Jira)
            .unwrap()
            .edit;
            assert!(
                matches!(edit, PatchEdit::FindReplace { matches: m, .. } if m == matches),
                "{matches:?}"
            );
        }
        let edit = PatchEditParams {
            format: Some("adf".to_string()),
            ..section_edit("{\"version\":1,\"type\":\"doc\",\"content\":[]}")
        }
        .edit(PatchProduct::Confluence)
        .unwrap()
        .edit;
        assert!(matches!(edit, PatchEdit::ReplaceSection { content, .. } if content.is_empty()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_patch_replaces_the_section_and_reports_it() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tool = JiraiyaServer::new();

        let dry_run = ConfluencePatchParams {
            id: "12345".to_string(),
            edit: PatchEditParams {
                dry_run: true,
                ..section_edit("Build it.")
            },
            version: Some(3),
            ..ConfluencePatchParams::default()
        };
        let result = tool.confluence_patch(Parameters(dry_run)).await.unwrap();
        // The diff reads as a block, not as one escaped line.
        assert!(text(&result).contains("diff: |"), "{}", text(&result));
        let (yaml, warnings) = parse_with_warnings(&text(&result));
        assert!(warnings.is_empty());
        assert_eq!(yaml["dry_run"], true);
        assert_eq!(yaml["updated"], false);
        assert_eq!(yaml["version"], 4);
        assert_eq!(
            yaml["target"],
            "section \"Install\" (h2) in the document: heading at block 1, body block 2"
        );
        assert!(yaml["diff"]
            .as_str()
            .unwrap()
            .contains("-Run it.\n+Build it.\n"));
        assert!(put_bodies(&server).await.is_empty());

        let write = ConfluencePatchParams {
            id: "12345".to_string(),
            edit: section_edit("Build it."),
            detach_comments: true,
            unlink_media: true,
            ..ConfluencePatchParams::default()
        };
        let result = tool.confluence_patch(Parameters(write)).await.unwrap();
        let (yaml, _) = parse_with_warnings(&text(&result));
        assert_eq!(yaml["updated"], true);
        assert!(yaml.get("dry_run").is_none());
        assert!(yaml.get("matches").is_none());
        let sent = put_bodies(&server).await;
        let written: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        let mut expected = sectioned_body();
        expected["content"][1]["content"][0]["text"] = serde_json::json!("Build it.");
        assert_eq!(written, expected);

        let stale = ConfluencePatchParams {
            id: "12345".to_string(),
            edit: section_edit("Build it."),
            version: Some(2),
            ..ConfluencePatchParams::default()
        };
        let err = tool.confluence_patch(Parameters(stale)).await.unwrap_err();
        assert!(
            err.message.starts_with("Version conflict"),
            "{}",
            err.message
        );
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_over_unpublished_editor_changes_needs_overwrite_editor_draft() {
        // Issue rust-works/jiraiya#485.
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, content_type, "12345").await;
            crate::test_support::mount_editor_draft(
                &server,
                content_type.collection(),
                "12345",
                "Plan",
                &crate::test_support::paragraph_body("Unpublished."),
            )
            .await;
            let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
            for dry_run in [true, false] {
                let mut params = ConfluencePatchParams {
                    id: "12345".to_string(),
                    edit: PatchEditParams {
                        dry_run,
                        ..section_edit("Build it.")
                    },
                    ..ConfluencePatchParams::default()
                };
                let err = patch_confluence(content_type, &params)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.ends_with("To write it anyway, set `overwrite_editor_draft: true`"),
                    "{err}"
                );
                params.overwrite_editor_draft = true;
                let yaml = patch_confluence(content_type, &params).await.unwrap();
                let (_, warnings) = parse_with_warnings(&yaml);
                assert!(
                    warnings[0].contains("in the Confluence editor differs"),
                    "{warnings:?}"
                );
            }
            assert_eq!(put_bodies(&server).await.len(), 1);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_blog_patch_edits_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::BlogPost, "777").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let params = ConfluencePatchParams {
            id: "777".to_string(),
            edit: find("Call", "Use"),
            ..ConfluencePatchParams::default()
        };
        let result = JiraiyaServer::new()
            .confluence_blog_patch(Parameters(params))
            .await
            .unwrap();
        let (yaml, _) = parse_with_warnings(&text(&result));
        assert_eq!(yaml["matches"], 1);
        assert_eq!(
            yaml["edit"],
            "replaced 1 match of \"Call\" with \"Use\" in the document"
        );
        assert_eq!(put_bodies(&server).await.len(), 1);

        let err = JiraiyaServer::new()
            .confluence_blog_patch(Parameters(ConfluencePatchParams {
                id: "777".to_string(),
                edit: PatchEditParams::default(),
                ..ConfluencePatchParams::default()
            }))
            .await
            .unwrap_err();
        assert!(
            err.message.starts_with("Name the section"),
            "{}",
            err.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_patch_sends_only_the_description() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let params = JiraPatchParams {
            key: "PROJ-1".to_string(),
            field: None,
            edit: PatchEditParams {
                section: Some("Usage".to_string()),
                append: true,
                content: Some("Then stop.".to_string()),
                ..PatchEditParams::default()
            },
            overwrite_changed_section: false,
        };
        let result = JiraiyaServer::new()
            .jira_patch(Parameters(params))
            .await
            .unwrap();
        let (yaml, _) = parse_with_warnings(&text(&result));
        assert_eq!(yaml["edit"], "appended 1 block to section \"Usage\" (h2)");
        assert!(yaml.get("version").is_none());
        let mut expected = sectioned_body();
        expected["content"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "paragraph", "content": [
                {"type": "text", "text": "Then stop."}]}));
        assert_eq!(
            put_bodies(&server).await,
            [serde_json::json!({"fields": {"description": expected}})]
        );

        let err = JiraiyaServer::new()
            .jira_patch(Parameters(JiraPatchParams::default()))
            .await
            .unwrap_err();
        assert!(
            err.message.starts_with("Name the section"),
            "{}",
            err.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_that_changes_nothing_sends_nothing_and_says_so() {
        // Issue rust-works/jiraiya#598.
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, content_type, "12345").await;
            let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
            for dry_run in [true, false] {
                let params = ConfluencePatchParams {
                    id: "12345".to_string(),
                    edit: PatchEditParams {
                        dry_run,
                        ..find("Call", "Call")
                    },
                    ..ConfluencePatchParams::default()
                };
                let reply = patch_confluence(content_type, &params).await.unwrap();
                let (yaml, _) = parse_with_warnings(&reply);
                assert_eq!(yaml["updated"], false, "{reply}");
                assert_eq!(yaml["unchanged"], true, "{reply}");
                assert_eq!(yaml["version"], 3, "{reply}");
            }
            assert!(put_bodies(&server).await.is_empty());
        }

        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let params = JiraPatchParams {
            key: "PROJ-1".to_string(),
            field: None,
            edit: find("Call", "Call"),
            overwrite_changed_section: false,
        };
        let reply = patch_jira(&params).await.unwrap();
        let (yaml, _) = parse_with_warnings(&reply);
        assert_eq!(yaml["updated"], false, "{reply}");
        assert_eq!(yaml["unchanged"], true, "{reply}");
        assert!(yaml.get("version").is_none(), "{reply}");
        assert!(put_bodies(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_reports_only_the_version_confluence_names() {
        // Issue rust-works/jiraiya#999: sent as version 4, over version 3.
        for answered in [Some(4), None] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
            if let Some(version) = answered {
                crate::test_support::mount_kept_version(&server, "pages", "12345", version).await;
            }
            let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
            let params = ConfluencePatchParams {
                id: "12345".to_string(),
                edit: find("Call", "Use"),
                ..ConfluencePatchParams::default()
            };
            let reply = patch_confluence(ConfluenceContentType::Page, &params)
                .await
                .unwrap();
            let (yaml, _) = parse_with_warnings(&reply);
            assert_eq!(yaml["updated"], true, "{reply}");
            assert_eq!(
                yaml.get("version").and_then(serde_norway::Value::as_u64),
                answered.map(u64::from),
                "{reply}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_of_a_draft_keeps_its_version() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Plan", "status": "draft", "spaceId": "1",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format":
                        {"value": crate::test_support::sectioned_body().to_string()}}
                })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        crate::test_support::mount_kept_version(&server, "pages", "12345", 1).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let params = ConfluencePatchParams {
            id: "12345".to_string(),
            edit: find("Call", "Use"),
            ..ConfluencePatchParams::default()
        };
        let reply = patch_confluence(ConfluenceContentType::Page, &params)
            .await
            .unwrap();
        let (yaml, _) = parse_with_warnings(&reply);
        assert_eq!(yaml["updated"], true, "{reply}");
        assert_eq!(yaml["version"], 1, "{reply}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_confluence_makes_no_version_for_says_so() {
        // Issue rust-works/jiraiya#596.
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, content_type, "12345").await;
            crate::test_support::mount_kept_version(&server, content_type.collection(), "12345", 3)
                .await;
            let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
            let params = ConfluencePatchParams {
                id: "12345".to_string(),
                edit: find("Call", "Use"),
                ..ConfluencePatchParams::default()
            };
            let reply = patch_confluence(content_type, &params).await.unwrap();
            let (yaml, warnings) = parse_with_warnings(&reply);
            assert_eq!(yaml["updated"], false, "{reply}");
            assert!(yaml.get("unchanged").is_none(), "{reply}");
            assert_eq!(yaml["version"], 3, "{reply}");
            assert_eq!(
                warnings,
                [format!(
                    "Confluence accepted the update of {} 12345 but made no new version: it is \
                     still at version 3",
                    content_type.noun()
                )]
            );
            assert_eq!(put_bodies(&server).await.len(), 1);
        }
    }

    #[test]
    fn the_parameters_deserialize_flat() {
        let params: ConfluencePatchParams = serde_json::from_value(serde_json::json!({
            "id": "1", "section": "S", "content": "x", "version": 3, "dry_run": true
        }))
        .unwrap();
        assert_eq!(params.edit.section.as_deref(), Some("S"));
        assert_eq!(params.version, Some(3));
        assert!(params.edit.dry_run);
        let params: JiraPatchParams = serde_json::from_value(serde_json::json!({
            "key": "PROJ-1", "find": "a", "replace": "b", "all": true
        }))
        .unwrap();
        assert!(params.edit.all);
    }

    #[test]
    fn the_tools_take_the_flattened_edit_parameters() {
        let server = JiraiyaServer::new();
        for name in [
            "confluence_patch",
            "confluence_blog_patch",
            "jira_patch",
            "jira_comment_patch",
        ] {
            let tool = server.tool_router.get(name).unwrap();
            let schema = serde_json::to_value(&*tool.input_schema).unwrap();
            for param in [
                "section", "content", "find", "replace", "all", "nth", "dry_run",
            ] {
                assert!(
                    schema["properties"].get(param).is_some(),
                    "{name} lacks {param}: {schema}"
                );
            }
            let confluence = name.starts_with("confluence");
            assert_eq!(schema["properties"].get("version").is_some(), confluence);
            assert_eq!(
                schema["properties"].get("detach_comments").is_some(),
                confluence
            );
        }
    }

    // ── Reading a section (rust-works/jiraiya#533) ──────────────────

    fn params<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_section_parameters_go_together() {
        for value in [
            serde_json::json!({"level": 2}),
            serde_json::json!({"occurrence": 1}),
        ] {
            let err = params::<SectionReadParams>(value)
                .selector()
                .unwrap_err()
                .to_string();
            assert!(err.contains("they go with `section`"), "{err}");
        }
        let selector = params::<SectionReadParams>(
            serde_json::json!({"section": "S", "level": 2, "occurrence": 1}),
        )
        .selector()
        .unwrap();
        assert_eq!(
            selector,
            Some(SectionSelector {
                heading: "S".to_string(),
                level: Some(2),
                occurrence: Some(1),
            })
        );
        assert_eq!(SectionReadParams::default().selector().unwrap(), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_page_section_is_read_refused_by_write_and_taken_back_by_patch() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tool = JiraiyaServer::new();

        let read = serde_json::json!({"id": "12345", "section": "Install"});
        let result = tool
            .confluence_read(Parameters(params(read.clone())))
            .await
            .unwrap();
        let section = text(&result);
        assert!(
            section.starts_with("---\ntype: confluence-section\n"),
            "{section}"
        );
        assert!(section.ends_with("## Install\n\nRun it.\n"), "{section}");

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("section.md");
        let mut to_file = read;
        to_file["output_file"] = serde_json::json!(out.to_str().unwrap());
        let result = tool
            .confluence_read_to_file(Parameters(params(to_file)))
            .await
            .unwrap();
        assert!(text(&result).contains("format: jfm"), "{}", text(&result));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), section);

        for (read, wanted) in [
            (
                serde_json::json!({"id": "12345", "section": "S", "format": "adf"}),
                "`section` returns JFM only",
            ),
            (
                serde_json::json!({"id": "12345", "section": "S", "rendered": true}),
                "cannot be combined with `rendered`",
            ),
            (
                serde_json::json!({"id": "12345", "level": 2}),
                "they go with `section`",
            ),
        ] {
            let err = tool
                .confluence_read(Parameters(params(read.clone())))
                .await
                .unwrap_err();
            assert!(err.message.contains(wanted), "{}", err.message);
            let mut to_file = read;
            to_file["output_file"] =
                serde_json::json!(dir.path().join("other.md").to_str().unwrap());
            assert!(tool
                .confluence_read_to_file(Parameters(params(to_file)))
                .await
                .is_err());
        }

        // Neither as the body nor as a document is it written.
        for write in [
            serde_json::json!({"id": "12345", "content": section}),
            serde_json::json!({"id": "12345", "content": section, "format": "adf"}),
        ] {
            let err = tool
                .confluence_write(Parameters(params(write)))
                .await
                .unwrap_err();
            assert!(
                err.message
                    .contains("a read of one section, not a whole body"),
                "{}",
                err.message
            );
        }
        assert!(put_bodies(&server).await.is_empty());

        let patch = serde_json::json!({
            "id": "12345",
            "section": "Install",
            "content": section.replace("Run it.", "Build it."),
        });
        tool.confluence_patch(Parameters(params(patch)))
            .await
            .unwrap();
        let sent = put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        let written: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        let mut expected = sectioned_body();
        expected["content"][1]["content"][0]["text"] = serde_json::json!("Build it.");
        assert_eq!(written, expected);

        let stale = serde_json::json!({
            "id": "12345",
            "section": "Install",
            "content": section.replace("version: 3", "version: 2"),
        });
        let err = tool
            .confluence_patch(Parameters(params(stale)))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("changed after version 2"),
            "{}",
            err.message
        );
        let other = serde_json::json!({
            "id": "12345",
            "section": "Usage",
            "content": section,
        });
        assert!(tool
            .confluence_patch(Parameters(params(other)))
            .await
            .is_err());
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_blog_post_section_is_read() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::BlogPost, "777").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tool = JiraiyaServer::new();
        let result = tool
            .confluence_blog_read(Parameters(params(
                serde_json::json!({"id": "777", "section": "Usage"}),
            )))
            .await
            .unwrap();
        let section = text(&result);
        assert!(section.contains("content_type: blogpost\n"), "{section}");
        assert!(section.ends_with("## Usage\n\nCall it.\n"), "{section}");

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("section.md");
        tool.confluence_blog_read_to_file(Parameters(params(serde_json::json!(
            {"id": "777", "section": "Usage", "output_file": out.to_str().unwrap()}
        ))))
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), section);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_issue_section_is_read_refused_by_write_and_taken_back_by_patch() {
        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tool = JiraiyaServer::new();

        let result = tool
            .jira_read(Parameters(params(
                serde_json::json!({"key": "PROJ-1", "section": "Install"}),
            )))
            .await
            .unwrap();
        let section = text(&result);
        assert!(
            section.starts_with("---\ntype: jira-section\n"),
            "{section}"
        );
        assert!(section.ends_with("## Install\n\nRun it.\n"), "{section}");

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("section.md");
        tool.jira_read_to_file(Parameters(params(serde_json::json!(
            {"key": "PROJ-1", "section": "Install", "output_file": out.to_str().unwrap()}
        ))))
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), section);

        for (read, wanted) in [
            (
                serde_json::json!({"key": "PROJ-1", "section": "S", "format": "adf"}),
                "`section` returns JFM only",
            ),
            (
                serde_json::json!({"key": "PROJ-1", "section": "S", "all_fields": true}),
                "cannot be combined with `fields` or `all_fields`",
            ),
            (
                serde_json::json!({"key": "PROJ-1", "occurrence": 2}),
                "they go with `section`",
            ),
        ] {
            let err = tool.jira_read(Parameters(params(read))).await.unwrap_err();
            assert!(err.message.contains(wanted), "{}", err.message);
        }

        let err = tool
            .jira_write(Parameters(params(
                serde_json::json!({"key": "PROJ-1", "content": section}),
            )))
            .await
            .unwrap_err();
        assert!(
            err.message
                .contains("a read of one section, not a whole body"),
            "{}",
            err.message
        );

        tool.jira_patch(Parameters(params(serde_json::json!({
            "key": "PROJ-1",
            "section": "Install",
            "content": section.replace("Run it.", "Build it."),
        }))))
        .await
        .unwrap();
        assert_eq!(put_bodies(&server).await.len(), 1);

        // As if the section had changed since it was read.
        let (before, after) = section.split_once("digest: sha256:").unwrap();
        let stale = format!("{before}digest: sha256:0{after}").replace("Run it.", "Build it.");
        let edit = |overwrite: bool| {
            params(serde_json::json!({
                "key": "PROJ-1",
                "section": "Install",
                "content": stale,
                "overwrite_changed_section": overwrite,
            }))
        };
        let err = tool.jira_patch(Parameters(edit(false))).await.unwrap_err();
        assert!(
            err.message.contains("has changed since it was read")
                && err
                    .message
                    .contains("set `overwrite_changed_section: true`"),
            "{}",
            err.message
        );
        assert_eq!(put_bodies(&server).await.len(), 1);
        let result = tool.jira_patch(Parameters(edit(true))).await.unwrap();
        let reply = text(&result);
        assert!(
            reply.contains("replacing it discards what was changed"),
            "{reply}"
        );
        assert_eq!(put_bodies(&server).await.len(), 2);

        let err = tool
            .jira_patch(Parameters(params(serde_json::json!({
                "key": "PROJ-1",
                "find": "Call",
                "replace": "Use",
                "overwrite_changed_section": true,
            }))))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("goes with a replace of a section"),
            "{}",
            err.message
        );
        assert_eq!(put_bodies(&server).await.len(), 2);
    }

    /// Issue rust-works/jiraiya#636: the cap cuts the warnings before what a
    /// patch wrote and the account of the edit after it, never the record.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_patch_keeps_what_was_written() {
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, content_type, "12345").await;
            // An update that made no new version, which a warning says.
            crate::test_support::mount_kept_version(&server, content_type.collection(), "12345", 3)
                .await;
            let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
            let _cap = cap_responses_at(20);
            let tool = JiraiyaServer::new();
            let write = |dry_run: bool| {
                let params = Parameters(ConfluencePatchParams {
                    id: "12345".to_string(),
                    edit: PatchEditParams {
                        dry_run,
                        ..find("Call", "Use")
                    },
                    ..ConfluencePatchParams::default()
                });
                let tool = &tool;
                async move {
                    match content_type {
                        ConfluenceContentType::Page => tool.confluence_patch(params).await,
                        ConfluenceContentType::BlogPost => tool.confluence_blog_patch(params).await,
                    }
                    .unwrap()
                }
            };

            assert_eq!(
                cut_answer(&write(false).await),
                "\n\n[output truncated]\nid: '12345'\nupdated: false\nversion: 3\n\n\n\
                 [output truncated]"
            );
            let preview = cut_answer(&write(true).await);
            assert!(!preview.contains("version:"), "{preview}");
        }

        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let _cap = cap_responses_at(20);
        // A section read without a `digest`, which a warning says.
        let section = format!(
            "---\ntype: jira-section\ninstance: {}\nkey: PROJ-1\nsection: '## Install'\n---\n\n\
             ## Install\n\nBuild it.\n",
            server.uri()
        );
        let result = JiraiyaServer::new()
            .jira_patch(Parameters(JiraPatchParams {
                key: "PROJ-1".to_string(),
                field: None,
                edit: section_edit(&section),
                overwrite_changed_section: false,
            }))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&result),
            "\n\n[output truncated]\nid: PROJ-1\nupdated: true\n\n\n[output truncated]"
        );
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    fn noted_patch(edit: PatchEditParams, message: &str) -> ConfluencePatchParams {
        ConfluencePatchParams {
            id: "12345".to_string(),
            edit,
            version_message: Some(message.to_string()),
            ..ConfluencePatchParams::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_stores_the_version_message_with_the_new_version() {
        // Issue rust-works/jiraiya#509.
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, content_type, "12345").await;
            let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
            for dry_run in [true, false] {
                let edit = PatchEditParams {
                    dry_run,
                    ..find("Call", "Use")
                };
                let reply = patch_confluence(content_type, &noted_patch(edit, "Why"))
                    .await
                    .unwrap();
                let (yaml, warnings) = parse_with_warnings(&reply);
                assert!(warnings.is_empty(), "{warnings:?}");
                assert_eq!(yaml["version_message"], "Why", "{reply}");
            }
            let sent = put_bodies(&server).await;
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["version"]["message"], "Why");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_says_when_the_version_message_was_not_recorded() {
        for (replace, kept) in [("Call", false), ("Use", true)] {
            let server = wiremock::MockServer::start().await;
            mount_sectioned_content(&server, ConfluenceContentType::Page, "12345").await;
            if kept {
                crate::test_support::mount_kept_version(&server, "pages", "12345", 3).await;
            }
            let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
            let params = noted_patch(find("Call", replace), "Why");
            let reply = patch_confluence(ConfluenceContentType::Page, &params)
                .await
                .unwrap();
            let (yaml, warnings) = parse_with_warnings(&reply);
            assert!(yaml.get("version_message").is_none(), "{reply}");
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].ends_with("The version message was not recorded."),
                "{warnings:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_with_a_blank_version_message_is_refused_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let params = noted_patch(find("Call", "Use"), "");
        let err = patch_confluence(ConfluenceContentType::Page, &params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is blank"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_field_and_comment_section_tools_round_trip_and_keep_capped_records() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        const TEXTAREA: &str = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": "customfield_10088",
                    "name": "Acceptance Criteria",
                    "custom": true,
                    "schema": {"type": "string", "custom": TEXTAREA}
                }])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "customfield_10088": {
                        "name": "Acceptance Criteria",
                        "schema": {"type": "string", "custom": TEXTAREA}
                    }
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "S",
                    "description": sectioned_body(),
                    "customfield_10088": sectioned_body()
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let comment_json = serde_json::json!({
            "id": "10010",
            "author": {"displayName": "Alice", "accountId": "acc-1"},
            "created": "2026-01-01T00:00:00.000+0000",
            "visibility": {"type": "role", "value": "Administrators"},
            "body": sectioned_body()
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json.clone()))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_json))
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tool = JiraiyaServer::new();

        // `field` without `section` on `jira_read` is refused.
        let err = tool
            .jira_read(Parameters(params(
                serde_json::json!({"key": "PROJ-1", "field": "Acceptance Criteria"}),
            )))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("pass `section` with it"),
            "{}",
            err.message
        );

        // Read field section -> patch field -> verify `field:` in reply & PUT body.
        let field_sec = text(
            &tool
                .jira_read(Parameters(params(serde_json::json!({
                    "key": "PROJ-1",
                    "field": "Acceptance Criteria",
                    "section": "Install"
                }))))
                .await
                .unwrap(),
        );
        assert!(
            field_sec.contains("field: customfield_10088\n"),
            "{field_sec}"
        );

        let field_reply = text(
            &tool
                .jira_patch(Parameters(params(serde_json::json!({
                    "key": "PROJ-1",
                    "field": "Acceptance Criteria",
                    "section": "Install",
                    "content": field_sec.replace("Run it.", "Test it.")
                }))))
                .await
                .unwrap(),
        );
        let (yaml, _) = parse_with_warnings(&field_reply);
        assert_eq!(yaml["id"], "PROJ-1", "{field_reply}");
        assert_eq!(yaml["field"], "customfield_10088", "{field_reply}");
        assert_eq!(yaml["updated"], true, "{field_reply}");

        // Read comment whole (JFM + ADF) and by section, then patch it.
        let whole_comment = text(
            &tool
                .jira_comment_read(Parameters(params(serde_json::json!({
                    "key": "PROJ-1",
                    "comment_id": "10010"
                }))))
                .await
                .unwrap(),
        );
        assert_eq!(
            whole_comment,
            "## Install\n\nRun it.\n\n## Usage\n\nCall it.\n"
        );

        let adf_comment: serde_json::Value = serde_json::from_str(&text(
            &tool
                .jira_comment_read(Parameters(params(serde_json::json!({
                    "key": "PROJ-1",
                    "comment_id": "10010",
                    "format": "adf"
                }))))
                .await
                .unwrap(),
        ))
        .unwrap();
        assert_eq!(adf_comment, sectioned_body());

        let err = tool
            .jira_comment_read(Parameters(params(serde_json::json!({
                "key": "PROJ-1",
                "comment_id": "10010",
                "section": "Install",
                "format": "adf"
            }))))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("`section` returns JFM only"),
            "{}",
            err.message
        );

        let comment_sec = text(
            &tool
                .jira_comment_read(Parameters(params(serde_json::json!({
                    "key": "PROJ-1",
                    "comment_id": "10010",
                    "section": "Install"
                }))))
                .await
                .unwrap(),
        );
        assert!(
            comment_sec.contains("comment_id: '10010'\n"),
            "{comment_sec}"
        );

        // Under a tight response cap, `jira_comment_patch` keeps `id`, `key` and `updated`.
        let _cap = cap_responses_at(20);
        let capped = tool
            .jira_comment_patch(Parameters(params(serde_json::json!({
                "key": "PROJ-1",
                "comment_id": "10010",
                "section": "Install",
                "content": comment_sec.replace("Run it.", "Ship it.")
            }))))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&capped),
            "id: '10010'\nkey: PROJ-1\nupdated: true\n\n\n[output truncated]"
        );

        let err = tool
            .jira_comment_patch(Parameters(params(serde_json::json!({
                "key": "PROJ-1",
                "comment_id": "10010",
                "find": "Call",
                "replace": "Use",
                "overwrite_changed_section": true
            }))))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("goes with a replace of a section"),
            "{}",
            err.message
        );
    }

    // ── attachment: references and upload_images (rust-works/jiraiya#937) ──

    use crate::test_support::image_upload::{
        self, body_file, writes, MEDIA_ID, OLD_ISSUE_MEDIA_ID, OLD_MEDIA_ID,
    };

    /// The `Usage` section of a body replaced with `content`.
    fn usage_edit(content: &str) -> PatchEditParams {
        PatchEditParams {
            section: Some("Usage".to_string()),
            ..section_edit(content)
        }
    }

    /// The `Usage` section of a body replaced with the file `path`, uploading
    /// its images.
    fn upload_edit(path: &str, dry_run: bool) -> PatchEditParams {
        PatchEditParams {
            content: None,
            content_path: Some(path.to_string()),
            upload_images: true,
            dry_run,
            ..usage_edit("")
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_patch_embeds_attachments_and_uploads_images_of_a_file() {
        let server = image_upload::confluence().await;
        image_upload::set_page_body(&server, &image_upload::usage_body("Call it.")).await;
        image_upload::attach_old_png(&server, "pages", "12345").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tool = JiraiyaServer::new();
        let patch = |edit| {
            tool.confluence_patch(Parameters(ConfluencePatchParams {
                id: "12345".to_string(),
                edit,
                ..ConfluencePatchParams::default()
            }))
        };

        let err = patch(usage_edit("![n](attachment:none.png)"))
            .await
            .unwrap_err();
        assert!(err.message.contains("Unknown attachment"), "{err:?}");
        // Inline content names no file for a local path to be relative to.
        let inline = PatchEditParams {
            upload_images: true,
            ..usage_edit("![s](shot.png)")
        };
        let err = patch(inline).await.unwrap_err();
        assert!(err.message.contains("content_path"), "{err:?}");
        let (_dir, file) = body_file("![o](attachment:old.png)\n\n![s](shot.png)\n");
        patch(upload_edit(&file, true)).await.unwrap();
        assert!(writes(&server).await.is_empty());

        patch(upload_edit(&file, false)).await.unwrap();
        assert_eq!(
            writes(&server).await,
            [
                "POST /wiki/rest/api/content/12345/child/attachment",
                "PUT /wiki/api/v2/pages/12345"
            ]
        );
        let sent = image_upload::sent_adf(&server, "PUT /wiki/api/v2/pages/12345").await;
        assert!(
            sent.contains(OLD_MEDIA_ID) && sent.contains(MEDIA_ID),
            "{sent}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_jira_patch_tools_embed_an_attachment_of_the_issue() {
        let server = image_upload::jira().await;
        image_upload::set_description(&server, &image_upload::usage_body("Call it."), true).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/10",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "10", "body": image_upload::usage_body("Call it.")}),
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tool = JiraiyaServer::new();
        let content = "![o](attachment:old.png)";

        tool.jira_patch(Parameters(JiraPatchParams {
            key: "PROJ-1".to_string(),
            edit: usage_edit(content),
            ..JiraPatchParams::default()
        }))
        .await
        .unwrap();
        tool.jira_comment_patch(Parameters(JiraCommentPatchParams {
            key: "PROJ-1".to_string(),
            comment_id: "10".to_string(),
            edit: usage_edit(content),
            ..JiraCommentPatchParams::default()
        }))
        .await
        .unwrap();

        assert_eq!(
            writes(&server).await,
            [
                "PUT /rest/api/3/issue/PROJ-1",
                "PUT /rest/api/3/issue/PROJ-1/comment/10"
            ]
        );
        for request in server.received_requests().await.unwrap() {
            if request.method == wiremock::http::Method::PUT {
                let sent = String::from_utf8(request.body).unwrap();
                assert!(sent.contains(OLD_ISSUE_MEDIA_ID), "{sent}");
            }
        }
    }
}
