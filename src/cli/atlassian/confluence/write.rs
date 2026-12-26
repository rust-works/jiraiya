//! CLI command for writing content to Confluence pages.

use std::borrow::Cow;

use anyhow::Result;
use clap::Parser;

use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{ConfluenceApi, StorageVersionCheck, WRITE_CLI};
use crate::atlassian::confluence_links::{body_warnings, LinkWrite};
use crate::atlassian::confluence_media::{
    check_unknown_media, resolve_write_media, BodyWrite, OnUnknownMedia, RebuiltMedia,
};
use crate::atlassian::confluence_types::{ConfluenceContentType, PageStatus};
use crate::atlassian::confluence_write::{
    borrowed_reference_warnings, check_target, check_version_message, describes_other_target,
    draft_message_warning, name_refused_target, plan_page_write, unchanged_message,
    unrecorded_message_note, would_update_verdict, written_message, OnMismatch, OnStaleVersion,
    PageContent, PageWritePlan, INVALID_VERDICT, NO_CHANGES_VERDICT, UNKNOWN_VERDICT,
};
use crate::atlassian::editor_draft::{check_write_draft, OnEditorDraft};
use crate::atlassian::inline_comment::{check_write_anchors_after, OnDetach};
use crate::atlassian::media_embed::{
    has_embeddable_images, ApproveUploads, ConfluenceAttachmentStore,
};
use crate::atlassian::pasted_url::offline_reason;
use crate::atlassian::raw_body::{check_raw_body, RawFormat};
use crate::atlassian::recheck::recheck_write_with_media;
use crate::cli::atlassian::confluence::storage;
use crate::cli::atlassian::format::ConfluenceWriteFormat;
use crate::cli::atlassian::helpers::{
    apply_prompt, ask_on_terminal, confirm_uploads, create_client, embed_input_images,
    print_dry_run, print_new_warnings, print_version_message, print_write_warnings, read_input,
    UPLOAD_IMAGES_HELP,
};
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_eprintln, safe_println};

/// Pushes content to a Confluence page.
#[derive(Parser)]
pub struct WriteCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `storage` sends the input as it is, as the body, to
    /// Confluence Server or Data Center: no frontmatter is read, the title
    /// stays, and --expected-version or --ignore-version is required.
    #[arg(long, value_enum, default_value_t = ConfluenceWriteFormat::Jfm)]
    pub format: ConfluenceWriteFormat,

    /// With `--format storage`, the version the new body was written from (a
    /// read reports it). The write is refused if the content has changed since.
    #[arg(long, value_name = "VERSION", conflicts_with = "ignore_version")]
    pub expected_version: Option<u32>,

    /// Writes a document that describes another page, site or content type,
    /// applying only its title and body. Warns if the body carries borrowed
    /// `annotation` marks or attachment media from another page.
    #[arg(long)]
    pub allow_mismatch: bool,

    /// Overwrites the page even when it has changed since the document was read:
    /// it is at another version or, for a live doc, no longer has the content of
    /// the document's `digest`.
    #[arg(long)]
    pub ignore_version: bool,

    /// Writes a body that drops the highlight of open inline comments,
    /// detaching them from the text. Without it such a write is refused. A
    /// comment made after the document was read keeps its highlight without
    /// it, when the text it is on and around has not changed.
    #[arg(long)]
    pub detach_comments: bool,

    /// Writes a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`) as `UNKNOWN_ATTACHMENT`, unlinking them.
    /// Unchanged media already on the page keeps its reference from storage
    /// format without this flag; any other unknown media is refused without it.
    #[arg(long)]
    pub unlink_media: bool,
    /// Sends the write even when the document has the page's own title and
    /// body. Without it such a write is skipped, unless `--message` is given.
    /// Confluence may accept the sent write without making a new version, and
    /// the command then says so.
    #[arg(long)]
    pub allow_unchanged: bool,

    /// Writes even though the page's draft in the Confluence editor differs
    /// from the page, discarding unpublished changes it may hold. Without it
    /// such a write is refused.
    #[arg(long)]
    pub overwrite_editor_draft: bool,

    /// A message to store with the new version, which `confluence history`
    /// shows. A write with a message is sent even when the document has the
    /// page's own title and body, except to a draft, which keeps no message.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Shows what would change without writing. Reads the page to compare it
    /// with the document. With `--upload-images` nothing is uploaded.
    ///
    /// The first line says the outcome: `would update v6 -> v7`, `no changes`,
    /// `would fail` for a document that is not valid ADF, or `unknown` when
    /// there are no credentials to read the page with. A read that fails is an
    /// error, and `--format storage` never says `unknown`.
    #[arg(long)]
    pub dry_run: bool,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,
}

impl WriteCommand {
    /// Embeds the images of JFM `input` in page `self.id` (`attachment:`
    /// references and, with `--upload-images`, local paths), and returns it
    /// with how many images were uploaded and what gives the client: the one
    /// the embedding made, or `make_client` when nothing needed embedding.
    ///
    /// Images are uploaded only once [`Self::check_write`] has accepted the
    /// write, and `approve` the upload unless `--force`.
    async fn embed_images<F>(
        &self,
        input: String,
        content_type: ConfluenceContentType,
        checks: WriteChecks,
        make_client: F,
        approve: ApproveUploads<'_>,
    ) -> Result<(
        String,
        usize,
        impl FnOnce() -> Result<(AtlassianClient, String)>,
    )>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        let embeds = matches!(self.format, ConfluenceWriteFormat::Jfm)
            && has_embeddable_images(&input, self.upload_images);
        let (input, uploaded, made, make_client) = if embeds {
            let (client, instance_url) = make_client()?;
            let api = ConfluenceApi::new(client);
            let embedded = {
                let store = ConfluenceAttachmentStore::new(&api, &self.id).of_type(content_type);
                let (command, api, instance_url) = (self, &api, instance_url.as_str());
                embed_input_images(
                    &store,
                    input,
                    self.file.as_deref(),
                    self.upload_images,
                    self.dry_run,
                    (!self.force).then_some(approve),
                    |preview| async move {
                        command
                            .check_write(&preview, content_type, checks, api, instance_url)
                            .await
                    },
                )
                .await?
            };
            (
                embedded.markdown,
                embedded.uploaded,
                Some((api.into_client(), instance_url)),
                None,
            )
        } else {
            (input, 0, None, Some(make_client))
        };
        let give = move || match (made, make_client) {
            (Some(made), _) => Ok(made),
            (None, Some(make_client)) => make_client(),
            (None, None) => anyhow::bail!("No Atlassian client was made"),
        };
        Ok((input, uploaded, give))
    }

    /// Reads `input` in the command's format.
    fn page_content(&self, input: &str) -> Result<PageContent> {
        match self.format {
            ConfluenceWriteFormat::Jfm => PageContent::from_document(input),
            ConfluenceWriteFormat::Adf => PageContent::from_adf_json(input),
            ConfluenceWriteFormat::Storage => {
                anyhow::bail!("--format storage is sent as it is, not read as a document")
            }
        }
    }

    /// Makes every check of the write of `input` that needs no upload, reading
    /// the page as the write does and writing nothing.
    async fn check_write(
        &self,
        input: &str,
        content_type: ConfluenceContentType,
        checks: WriteChecks,
        confluence: &ConfluenceApi,
        instance_url: &str,
    ) -> Result<()> {
        let content = self.page_content(input)?;
        if let Err(refusal) =
            check_target(&content, &self.id, content_type, None, checks.on_mismatch)
        {
            if describes_other_target(&content, &self.id, content_type) {
                return Err(name_refused_target(
                    refusal,
                    &content,
                    confluence,
                    content_type,
                    &self.id,
                    WRITE_CLI,
                )
                .await);
            }
            return Err(refusal);
        }
        let validated = schema_checked(&content)?;
        self.plan_write(
            &content,
            &validated,
            content_type,
            checks,
            confluence,
            instance_url,
        )
        .await?;
        Ok(())
    }

    /// Reads the page or blog post and plans the write of `content`, making
    /// every check that comes before the question, or `None` when there is
    /// nothing to write.
    async fn plan_write(
        &self,
        content: &PageContent,
        validated: &ValidatedAdfDocument,
        content_type: ConfluenceContentType,
        checks: WriteChecks,
        confluence: &ConfluenceApi,
        instance_url: &str,
    ) -> Result<
        Option<(
            ContentItem,
            PageWritePlan,
            ValidatedAdfDocument,
            Option<RebuiltMedia>,
        )>,
    > {
        let api = confluence
            .content(content_type)
            .with_version_message(self.message.clone());
        let current = confluence
            .hint_content_type(
                api.get_content(&self.id).await,
                content_type,
                &self.id,
                WRITE_CLI,
            )
            .await?;
        // A comment added since the document was read keeps its highlight.
        let (content, kept) = content.keeping_added_highlights(&current, instance_url);
        let validated = match content {
            Cow::Owned(ref content) => schema_checked(content)?,
            Cow::Borrowed(_) => validated.clone(),
        };
        let content = content.as_ref();
        let mut plan = plan_page_write(
            content,
            &self.id,
            &current,
            instance_url,
            checks.on_mismatch,
            checks.on_stale,
        )?;
        AttachmentRefs::of_doc(&content.adf)
            .check(&AttachmentRefs::of_stored(current.body_adf.as_ref()))?;
        let (media_warnings, rebuilt) = resolve_write_media(
            &api,
            &current,
            &validated,
            BodyWrite::Document,
            content_type,
            &self.id,
            checks.on_unknown_media,
        )
        .await?;
        if let Some(warning) = draft_message_warning(api.version_message(), &current) {
            plan.push_warning(warning);
        }
        if self.skips(&plan) {
            self.report_skipped(&plan, content_type);
            return Ok(None);
        }
        // Shown with the write's other warnings, once there is a write to
        // make: a skipped one unlinks nothing (rust-works/jiraiya#808).
        plan.warnings.extend(kept.note());
        plan.warnings.extend(media_warnings);
        // The update checks the title again, but a taken one is better found
        // before the question is asked.
        api.check_title_change(&self.id, &current, plan.title.as_deref())
            .await?;
        plan.warnings.extend(
            check_write_anchors_after(
                &api,
                &self.id,
                &current,
                &validated,
                checks.on_detach,
                &kept.unkept,
            )
            .await?,
        );
        plan.warnings
            .extend(check_write_draft(&api, &self.id, &current, checks.on_editor_draft).await?);
        Ok(Some((current, plan, validated, rebuilt)))
    }

    /// Reads input and pushes to the Confluence page.
    pub async fn execute(self) -> Result<()> {
        self.execute_as(ConfluenceContentType::Page).await
    }

    /// Reads input and pushes it to the page or blog post `self.id`.
    pub(crate) async fn execute_as(self, content_type: ConfluenceContentType) -> Result<()> {
        self.dispatch(content_type, create_client).await
    }

    /// Runs the command, building a client with `make_client` only once the
    /// input has passed every check that needs no request, or to say what the
    /// ID is of a document refused as describing something else.
    async fn dispatch<F>(self, content_type: ConfluenceContentType, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        self.dispatch_asking(content_type, make_client, &confirm_uploads, ask_on_terminal)
            .await
    }

    /// [`Self::dispatch`], putting the question before an upload to `approve`
    /// and the one before the write to `confirm`.
    async fn dispatch_asking<F, C>(
        self,
        content_type: ConfluenceContentType,
        make_client: F,
        approve: ApproveUploads<'_>,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
        C: FnOnce(&str) -> Result<bool>,
    {
        check_version_message(self.message.as_deref())?;
        if self.format == ConfluenceWriteFormat::Storage {
            return self.write_storage(content_type, make_client, confirm).await;
        }
        if self.expected_version.is_some() {
            anyhow::bail!(
                "--expected-version is only for --format storage: a JFM document carries its \
                 version in its frontmatter"
            );
        }
        let input = read_input(self.file.as_deref())?;
        let on_mismatch = if self.allow_mismatch {
            OnMismatch::Allow
        } else {
            OnMismatch::Refuse(Some("pass --allow-mismatch"))
        };
        let on_stale = if self.ignore_version {
            OnStaleVersion::Overwrite
        } else {
            OnStaleVersion::Refuse(Some("pass --ignore-version"))
        };
        let on_unknown_media = if self.unlink_media {
            OnUnknownMedia::Unlink
        } else {
            OnUnknownMedia::Refuse(Some("pass --unlink-media"))
        };
        let checks = WriteChecks {
            on_mismatch,
            on_stale,
            on_detach: if self.detach_comments {
                OnDetach::Allow
            } else {
                OnDetach::Refuse(Some("pass --detach-comments"))
            },
            on_unknown_media,
            on_editor_draft: if self.overwrite_editor_draft {
                OnEditorDraft::Overwrite
            } else {
                OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"))
            },
        };
        let (input, uploaded, make_client) = self
            .embed_images(input, content_type, checks, make_client, approve)
            .await?;
        let content = self.page_content(&input)?;
        let mismatches = match check_target(&content, &self.id, content_type, None, on_mismatch) {
            Ok(mismatches) => mismatches,
            Err(refusal) => {
                // A document for another kind of content may be written to an ID
                // that is not the command's: say so rather than how to write it.
                if describes_other_target(&content, &self.id, content_type) {
                    if let Ok((client, _)) = make_client() {
                        let api = ConfluenceApi::new(client);
                        return Err(name_refused_target(
                            refusal,
                            &content,
                            &api,
                            content_type,
                            &self.id,
                            WRITE_CLI,
                        )
                        .await);
                    }
                }
                return Err(refusal);
            }
        };

        if self.dry_run {
            return self
                .dry_run(&content, content_type, checks, &mismatches, make_client)
                .await;
        }

        // Validate before the first request is made.
        let validated = schema_checked(&content)?;
        let (client, instance_url) = make_client()?;
        let confluence = ConfluenceApi::new(client);
        let Some((current, plan, validated, rebuilt)) = self
            .plan_write(
                &content,
                &validated,
                content_type,
                checks,
                &confluence,
                &instance_url,
            )
            .await?
        else {
            return Ok(());
        };
        let api = confluence
            .content(content_type)
            .with_version_message(self.message.clone());

        // `None` with `--force`, which asks nothing.
        let prompt = apply_prompt(uploaded, &format!("{content_type} {}", self.id));
        let confirm = (!self.force).then_some(move || confirm(&prompt));
        run_write(
            content_type,
            &current,
            &validated,
            rebuilt,
            &plan,
            checks,
            content.listed_comment_markers(&current, &instance_url),
            confirm,
            &api,
        )
        .await
    }

    /// `--format storage`: the input is the body, as it is.
    async fn write_storage<F, C>(
        &self,
        content_type: ConfluenceContentType,
        make_client: F,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
        C: FnOnce(&str) -> Result<bool>,
    {
        for (given, flag) in [
            (self.allow_mismatch, "--allow-mismatch"),
            (self.detach_comments, "--detach-comments"),
            (self.unlink_media, "--unlink-media"),
            (self.overwrite_editor_draft, "--overwrite-editor-draft"),
            (self.upload_images, "--upload-images"),
        ] {
            if given {
                anyhow::bail!(
                    "{flag} does not apply to --format storage, which sends the body as it is"
                );
            }
        }
        let check = StorageVersionCheck::choose(
            self.expected_version,
            self.ignore_version,
            "--expected-version",
            "--ignore-version",
        )?;
        let body = read_input(self.file.as_deref())?;
        check_raw_body(&body, RawFormat::Storage)?;
        let (client, _) = make_client()?;
        let write = storage::WriteStorage {
            content_type,
            id: &self.id,
            body: &body,
            check,
            message: self.message.as_deref(),
            allow_unchanged: self.allow_unchanged,
            force: self.force,
            dry_run: self.dry_run,
        };
        let prompt = apply_prompt(0, &format!("{content_type} {}", self.id));
        storage::run_write(&ConfluenceApi::new(client), &write, move || {
            confirm(&prompt)
        })
        .await
    }

    /// Shows the write that would be made.
    async fn dry_run<F>(
        &self,
        content: &PageContent,
        content_type: ConfluenceContentType,
        checks: WriteChecks,
        mismatches: &[String],
        make_client: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        // A write refuses such a document whatever the page holds.
        let invalid = schema_checked(content).is_err();
        let mut sent = None;
        let (verdict, title, status) = match make_client() {
            Ok((client, instance_url)) => {
                let confluence = ConfluenceApi::new(client);
                let api = confluence
                    .content(content_type)
                    .with_version_message(self.message.clone());
                let current = confluence
                    .hint_content_type(
                        api.get_content(&self.id).await,
                        content_type,
                        &self.id,
                        WRITE_CLI,
                    )
                    .await?;
                let (kept_content, kept) =
                    content.keeping_added_highlights(&current, &instance_url);
                let content = kept_content.as_ref();
                let mut plan = plan_page_write(
                    content,
                    &self.id,
                    &current,
                    &instance_url,
                    checks.on_mismatch,
                    checks.on_stale,
                )?;
                AttachmentRefs::of_doc(&content.adf)
                    .check(&AttachmentRefs::of_stored(current.body_adf.as_ref()))?;
                let (media_warnings, _) = resolve_write_media(
                    &api,
                    &current,
                    &content.adf,
                    BodyWrite::Document,
                    content_type,
                    &self.id,
                    checks.on_unknown_media,
                )
                .await?;
                if let Some(warning) = draft_message_warning(api.version_message(), &current) {
                    plan.push_warning(warning);
                }
                if !invalid && self.skips(&plan) {
                    safe_println!("{NO_CHANGES_VERDICT}");
                    self.report_skipped(&plan, content_type);
                    return Ok(());
                }
                plan.warnings.extend(kept.note());
                plan.warnings.extend(media_warnings);
                print_write_warnings(&plan.warnings);
                // The write checks the new title against the space as it sends it.
                api.check_title_change(&self.id, &current, plan.title.as_deref())
                    .await?;
                print_write_warnings(
                    &check_write_anchors_after(
                        &api,
                        &self.id,
                        &current,
                        &content.adf,
                        checks.on_detach,
                        &kept.unkept,
                    )
                    .await?,
                );
                print_write_warnings(
                    &check_write_draft(&api, &self.id, &current, checks.on_editor_draft).await?,
                );
                let verdict =
                    would_update_verdict(plan.base_version, plan.next_version(), plan.unchanged);
                sent = Some(content.adf.clone());
                (verdict, plan.describe_title(), Some(plan.status))
            }
            // A dry run stays usable as an offline check of the document; it
            // just cannot say how the page would change.
            Err(err) => {
                let err = offline_reason(err)?;
                AttachmentRefs::of_doc(&content.adf).check(&AttachmentRefs::default())?;
                let media_warnings = check_unknown_media(
                    &content.adf,
                    BodyWrite::Document,
                    content_type,
                    &self.id,
                    checks.on_unknown_media,
                )?;
                safe_eprintln!(
                    "warning: the {content_type} was not read ({err:#}); checking the input alone"
                );
                print_write_warnings(&body_warnings(&content.adf, LinkWrite::Update));
                print_write_warnings(&media_warnings);
                if !mismatches.is_empty() {
                    print_write_warnings(&borrowed_reference_warnings(
                        &content.adf,
                        None,
                        &self.id,
                        content_type,
                        false,
                    ));
                }
                let title = content
                    .title()
                    .map_or_else(|| "<current title kept>".to_string(), ToString::to_string);
                (UNKNOWN_VERDICT.to_string(), title, None)
            }
        };
        if invalid {
            safe_println!("{INVALID_VERDICT}");
        } else {
            safe_println!("{verdict}");
        }
        print_dry_run(
            &self.id,
            sent.as_ref().unwrap_or(&content.adf),
            &title,
            status.map(PageStatus::as_str),
            self.message.as_deref(),
            content.source.as_deref(),
        )
    }
}

impl WriteCommand {
    /// Whether `plan` changes nothing and neither `--allow-unchanged` nor a
    /// `--message` that needs a version asks for it anyway, so the write is to
    /// be skipped.
    fn skips(&self, plan: &PageWritePlan) -> bool {
        plan.unchanged
            && !self.allow_unchanged
            && !plan.message_asks_for_a_version(self.message.as_deref())
    }

    /// Says that the write of `plan` was skipped as [`Self::skips`] it.
    fn report_skipped(&self, plan: &PageWritePlan, content_type: ConfluenceContentType) {
        let message = self.message.as_deref();
        print_write_warnings(&plan.skipped_warnings);
        let mut report = unchanged_message(content_type, &self.id, "pass --allow-unchanged");
        let unrecorded = unrecorded_message_note(message);
        if !unrecorded.is_empty() {
            report.push('.');
            report.push_str(unrecorded);
        }
        safe_println!("{report}");
    }
}

/// What a write does with a document that would lose something.
#[derive(Debug, Clone, Copy)]
struct WriteChecks {
    on_mismatch: OnMismatch,
    on_stale: OnStaleVersion,
    on_detach: OnDetach,
    on_unknown_media: OnUnknownMedia,
    on_editor_draft: OnEditorDraft,
}

/// Sends a write of the `content_type` planned on `current`, the content as
/// read, asking `confirm` first when there is one. What the write could lose is
/// checked again after a yes (see [`recheck_write_with_media`]).
#[allow(clippy::too_many_arguments)]
async fn run_write(
    content_type: ConfluenceContentType,
    current: &ContentItem,
    adf: &ValidatedAdfDocument,
    mut rebuilt: Option<RebuiltMedia>,
    plan: &PageWritePlan,
    checks: WriteChecks,
    listed: Option<&[String]>,
    confirm: Option<impl FnOnce() -> Result<bool>>,
    api: &dyn AtlassianApi,
) -> Result<()> {
    let id = current.id.as_str();
    let mut kept_body = None;
    print_write_warnings(&plan.warnings);
    if let Some(confirm) = confirm {
        safe_println!("About to update {id}:");
        safe_println!("  Title: {}", terminal::line(&plan.describe_title()));
        safe_println!("  Status: {}", plan.status.as_str());
        print_version_message(api.version_message());
        if !confirm()? {
            return Ok(());
        }
        // A comment may have been added, or a draft saved, while the
        // question waited.
        let rechecked = recheck_write_with_media(
            api,
            current,
            adf,
            checks.on_detach,
            checks.on_editor_draft,
            checks.on_unknown_media,
            listed,
        )
        .await?;
        print_new_warnings(&rechecked.warnings, &plan.warnings);
        rebuilt = rechecked.rebuilt;
        kept_body = rechecked.body;
    }
    let adf = kept_body.as_ref().unwrap_or(adf);

    let outcome = match &rebuilt {
        Some(rebuilt) => {
            api.update_rebuilt_content(id, adf, rebuilt, plan.title.as_deref(), plan.base_version)
                .await?
        }
        None => {
            api.update_content(id, adf, plan.title.as_deref(), plan.base_version)
                .await?
        }
    };
    let mut report = written_message(content_type, id, outcome);
    if outcome.kept().is_some() {
        report.push_str(unrecorded_message_note(api.version_message()));
    }
    safe_println!("{report}");

    Ok(())
}

/// `content`'s body, checked against the schema before anything is read. Its
/// `attachment:` references are checked once the page is read, against those
/// the page holds.
fn schema_checked(content: &PageContent) -> Result<ValidatedAdfDocument> {
    Ok(ValidatedAdfDocument::try_new_over(
        content.adf.clone(),
        content.source.as_deref(),
        &AttachmentRefs::of_doc(&content.adf),
    )?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    const DOCUMENT: &str = "---\ntype: confluence\ninstance: INSTANCE\npage_id: '12345'\ntitle: My Page\nspace_key: ENG\n---\n\nPage body\n";

    fn command(file: &std::path::Path) -> WriteCommand {
        WriteCommand {
            message: None,
            id: "12345".to_string(),
            file: Some(file.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            expected_version: None,
            allow_mismatch: false,
            ignore_version: false,
            detach_comments: false,
            unlink_media: false,
            allow_unchanged: false,
            overwrite_editor_draft: false,
            force: true,
            dry_run: false,
            upload_images: false,
        }
    }

    /// A page `12345` titled "Old" in `status`, accepting updates, in a space
    /// where no other page holds a title.
    async fn mock_page(status: &str, version: u32) -> wiremock::MockServer {
        mock_page_among(status, version, serde_json::json!([])).await
    }

    /// [`mock_page`], in a space where the title looked up is held by
    /// `holders`.
    async fn mock_page_among(
        status: &str,
        version: u32,
        holders: serde_json::Value,
    ) -> wiremock::MockServer {
        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
        mock_page_holding("Old", &empty, status, version, holders).await
    }

    /// [`mock_page_among`], with the page titled `title` and holding the ADF
    /// `body`.
    async fn mock_page_holding(
        title: &str,
        body: &serde_json::Value,
        status: &str,
        version: u32,
        holders: serde_json::Value,
    ) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", holders).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": title,
                    "status": status,
                    "spaceId": "98765",
                    "version": {"number": version},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        server
    }

    /// Writes `document` through `command` against the current mock page at
    /// version 3, returning the result and the bodies of the updates sent.
    async fn write(
        document: &str,
        adjust: impl FnOnce(&mut WriteCommand),
    ) -> (Result<()>, Vec<serde_json::Value>) {
        write_to(mock_page("current", 3).await, document, adjust).await
    }

    async fn write_to(
        server: wiremock::MockServer,
        document: &str,
        adjust: impl FnOnce(&mut WriteCommand),
    ) -> (Result<()>, Vec<serde_json::Value>) {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, document.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        adjust(&mut cmd);

        let result = cmd
            .dispatch(ConfluenceContentType::Page, || {
                let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                Ok((client, server.uri()))
            })
            .await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json().unwrap())
            .collect();
        (result, sent)
    }

    /// [`mock_page`] already titled "My Page" and holding [`DOCUMENT`]'s body,
    /// with Confluence's `null` for a paragraph's `localId`.
    async fn mock_unchanged_page() -> wiremock::MockServer {
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "attrs": {"localId": null},
             "content": [{"type": "text", "text": "Page body"}]}
        ]});
        mock_page_holding("My Page", &body, "current", 3, serde_json::json!([])).await
    }

    /// The paths of the requests `server` received.
    async fn requested_paths(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    #[tokio::test]
    async fn a_document_with_the_pages_own_title_and_body_is_not_written() {
        for dry_run in [false, true] {
            let server = mock_unchanged_page().await;
            // Without --force the write would ask; there is nothing to ask.
            let (result, sent) = write_to(server, DOCUMENT, |cmd| {
                cmd.force = false;
                cmd.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn an_unchanged_write_reads_the_page_and_nothing_else() {
        let server = mock_unchanged_page().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("INSTANCE", &server.uri())).unwrap();
        command(&file_path)
            .dispatch(ConfluenceContentType::Page, || {
                let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                Ok((client, server.uri()))
            })
            .await
            .unwrap();
        // No title lookup, no inline comments, no update.
        assert_eq!(
            requested_paths(&server).await,
            [
                "GET /wiki/api/v2/pages/12345",
                "GET /wiki/api/v2/spaces/98765"
            ]
        );
    }

    #[tokio::test]
    async fn allow_unchanged_writes_a_new_version_of_an_unchanged_document() {
        let server = mock_unchanged_page().await;
        let (result, sent) = write_to(server, DOCUMENT, |cmd| cmd.allow_unchanged = true).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["version"]["number"], 4);
        assert_eq!(sent[0]["title"], "My Page");
    }

    #[tokio::test]
    async fn a_write_confluence_makes_no_version_for_succeeds() {
        // Issue rust-works/jiraiya#596.
        let server = mock_unchanged_page().await;
        crate::test_support::mount_kept_version(&server, "pages", "12345", 3).await;
        let (result, sent) = write_to(server, DOCUMENT, |cmd| cmd.allow_unchanged = true).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
    }

    #[tokio::test]
    async fn a_changed_body_of_an_otherwise_unchanged_document_is_written() {
        let server = mock_unchanged_page().await;
        let document = DOCUMENT.replace("Page body", "Page body, edited");
        let (result, sent) = write_to(server, &document, |_| {}).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0]["body"]["value"]
            .as_str()
            .unwrap()
            .contains("Page body, edited"));
    }

    /// [`mock_page`] at version 3 whose draft in the Confluence editor holds
    /// an unpublished paragraph.
    async fn mock_edited_page() -> wiremock::MockServer {
        let server = mock_page("current", 3).await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Old",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn a_write_over_unpublished_editor_changes_is_refused_even_with_force() {
        // Issue #485: the write discarded the changes without a word.
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_edited_page().await, DOCUMENT, |cmd| {
                cmd.dry_run = dry_run;
            })
            .await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with(
                    "Refusing to write page 12345: its draft in the Confluence editor differs"
                ),
                "dry run {dry_run}: {message}"
            );
            assert!(
                message.ends_with("To write it anyway, pass --overwrite-editor-draft"),
                "{message}"
            );
            assert!(sent.is_empty(), "dry run {dry_run}: {sent:?}");
        }
    }

    #[tokio::test]
    async fn overwrite_editor_draft_writes_over_the_unpublished_changes() {
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_edited_page().await, DOCUMENT, |cmd| {
                cmd.overwrite_editor_draft = true;
                cmd.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert_eq!(sent.len(), usize::from(!dry_run), "dry run {dry_run}");
        }
    }

    #[tokio::test]
    async fn a_blog_post_with_unpublished_editor_changes_is_not_written() {
        for dry_run in [false, true] {
            let server = mock_blog_post_among(serde_json::json!([])).await;
            crate::test_support::mount_editor_draft(
                &server,
                "blogposts",
                "777",
                "Old",
                &crate::test_support::paragraph_body("Unpublished."),
            )
            .await;
            let (result, sent) = write_to_blog_post(server, BLOG_DOCUMENT, dry_run).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with("Refusing to write blog post 777: its draft"),
                "dry run {dry_run}: {message}"
            );
            assert!(sent.is_empty(), "dry run {dry_run}: {sent:?}");
        }
    }

    /// What happens while the write's prompt waits, and how it is answered.
    #[derive(Debug, Clone, Copy)]
    struct Waiting {
        draft_saved: bool,
        published: bool,
        agreed: bool,
    }

    const AGREED: Waiting = Waiting {
        draft_saved: false,
        published: false,
        agreed: true,
    };

    /// Writes [`DOCUMENT`] to page 12345, asking first, with `waiting`
    /// happening while it asks. Returns the result, whether it asked, and the
    /// numbers of draft reads and updates.
    async fn write_asking(
        waiting: Waiting,
        adjust: impl FnOnce(&mut WriteCommand),
    ) -> (Result<()>, bool, usize, usize) {
        let server = mock_page("current", 3).await;
        let asked = Arc::new(AtomicBool::new(false));
        if waiting.draft_saved {
            crate::test_support::mount_editor_draft_once(
                &server,
                "pages",
                "12345",
                "Old",
                &crate::test_support::paragraph_body("Saved meanwhile."),
                &asked,
            )
            .await;
        }
        if waiting.published {
            crate::test_support::mount_page_published_once(&server, "98765", 4, &asked).await;
        }
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        cmd.force = false;
        adjust(&mut cmd);

        let result = cmd
            .dispatch_asking(
                ConfluenceContentType::Page,
                || {
                    let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                    Ok((client, server.uri()))
                },
                &|_, _| Ok(true),
                |_: &str| {
                    asked.store(true, Ordering::SeqCst);
                    Ok(waiting.agreed)
                },
            )
            .await;
        (
            result,
            asked.load(Ordering::SeqCst),
            crate::test_support::draft_reads(&server).await,
            crate::test_support::put_bodies(&server).await.len(),
        )
    }

    #[tokio::test]
    async fn a_draft_saved_while_the_prompt_waits_is_not_written_over() {
        // Issue #555: the draft was only read before the question.
        let waiting = Waiting {
            draft_saved: true,
            ..AGREED
        };
        let (result, asked, reads, updates) = write_asking(waiting, |_| {}).await;
        assert!(asked);
        let message = result.unwrap_err().to_string();
        assert!(
            message.starts_with(
                "Refusing to write page 12345: its draft in the Confluence editor differs"
            ),
            "{message}"
        );
        assert!(
            message.ends_with("To write it anyway, pass --overwrite-editor-draft"),
            "{message}"
        );
        assert_eq!((reads, updates), (2, 0));
    }

    #[tokio::test]
    async fn overwrite_editor_draft_writes_over_a_draft_saved_while_the_prompt_waits() {
        let waiting = Waiting {
            draft_saved: true,
            ..AGREED
        };
        let (result, _, reads, updates) =
            write_asking(waiting, |cmd| cmd.overwrite_editor_draft = true).await;
        result.unwrap();
        assert_eq!((reads, updates), (2, 1));
    }

    #[tokio::test]
    async fn a_confirmed_write_reads_the_draft_again_before_sending() {
        let (result, asked, reads, updates) = write_asking(AGREED, |_| {}).await;
        result.unwrap();
        assert!(asked);
        assert_eq!((reads, updates), (2, 1));
    }

    #[tokio::test]
    async fn a_declined_write_reads_the_draft_once_and_sends_nothing() {
        let waiting = Waiting {
            agreed: false,
            ..AGREED
        };
        let (result, _, reads, updates) = write_asking(waiting, |_| {}).await;
        result.unwrap();
        assert_eq!((reads, updates), (1, 0));
    }

    #[tokio::test]
    async fn a_forced_write_asks_nothing_and_reads_the_draft_once() {
        let (result, asked, reads, updates) = write_asking(AGREED, |cmd| cmd.force = true).await;
        result.unwrap();
        assert!(!asked);
        assert_eq!((reads, updates), (1, 1));
    }

    #[tokio::test]
    async fn content_published_while_the_prompt_waits_is_a_version_conflict() {
        // Not unpublished changes: the draft may well match what was published.
        let waiting = Waiting {
            published: true,
            draft_saved: true,
            ..AGREED
        };
        let (result, _, _, updates) = write_asking(waiting, |_| {}).await;
        let message = result.unwrap_err().to_string();
        assert!(
            message.starts_with("Version conflict: page 12345 changed after version 3"),
            "{message}"
        );
        assert_eq!(updates, 0);
    }

    #[tokio::test]
    async fn writes_the_title_and_body_of_the_pages_own_document() {
        let (result, sent) = write(DOCUMENT, |_| {}).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["id"], "12345");
        assert_eq!(sent[0]["title"], "My Page");
        assert!(sent[0]["body"]["value"]
            .as_str()
            .unwrap()
            .contains("Page body"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn execute_writes_to_the_page() {
        let server = mock_page("current", 3).await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("INSTANCE", &server.uri())).unwrap();
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        command(&file_path).execute().await.unwrap();
        let puts: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(puts, ["/wiki/api/v2/pages/12345"]);
    }

    #[tokio::test]
    async fn a_title_another_page_holds_is_refused_by_the_write_and_its_dry_run() {
        let holder = serde_json::json!([{"id": "555", "title": "my page", "status": "archived"}]);
        for dry_run in [false, true] {
            let server = mock_page_among("current", 3, holder.clone()).await;
            let (result, sent) = write_to(server, DOCUMENT, |cmd| cmd.dry_run = dry_run).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains(
                    "The title \"My Page\" is taken in space ENG: archived page 555 is titled \
                     \"my page\""
                ),
                "{message}"
            );
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn a_title_another_page_holds_is_refused_before_the_question() {
        let holder = serde_json::json!([{"id": "555", "title": "My Page", "status": "current"}]);
        let server = mock_page_among("current", 3, holder).await;
        // Without --force the write would ask; the title is refused first.
        let (result, sent) = write_to(server, DOCUMENT, |cmd| cmd.force = false).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("page 555"), "{message}");
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_title_too_long_is_refused_before_a_request() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let long = "x".repeat(256);
        fs::write(&file_path, DOCUMENT.replace("My Page", &long)).unwrap();
        for dry_run in [false, true] {
            let mut cmd = command(&file_path);
            cmd.dry_run = dry_run;
            let err = cmd
                .dispatch(ConfluenceContentType::Page, || {
                    panic!("no client should be made")
                })
                .await
                .unwrap_err();
            assert!(err.to_string().contains("at most 255"), "{err}");
        }
    }

    #[tokio::test]
    async fn a_draft_takes_a_title_another_page_holds() {
        let holder = serde_json::json!([{"id": "555", "title": "My Page", "status": "current"}]);
        let server = mock_page_among("draft", 1, holder).await;
        let (result, sent) = write_to(
            server,
            &DOCUMENT.replace("space_key: ENG", "space_key: ENG\nstatus: draft"),
            |_| {},
        )
        .await;
        result.unwrap();
        assert_eq!(sent[0]["title"], "My Page");
    }

    #[tokio::test]
    async fn another_pages_document_sends_nothing() {
        let (result, sent) = write(&DOCUMENT.replace("'12345'", "'999'"), |_| {}).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("`page_id` is 999"), "{message}");
        assert!(message.contains("--allow-mismatch"), "{message}");
        assert!(sent.is_empty());
    }

    /// A blog post's document written to a blog post's ID with `confluence
    /// write` is refused, and the refusal says to use `confluence blog write`,
    /// which `--allow-mismatch` cannot do for it: not how to write it
    /// anyway. A dry run says so too.
    #[tokio::test]
    async fn a_blog_posts_document_given_a_blog_posts_id_names_the_blog_command() {
        let post = DOCUMENT.replace(
            "page_id: '12345'",
            "content_type: blogpost\npage_id: '12345'",
        );
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_read_as_the_other_type(
                &server,
                "12345",
                ConfluenceContentType::Page,
            )
            .await;
            let (result, sent) = write_to(server, &post, |cmd| cmd.dry_run = dry_run).await;
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.starts_with(
                    "12345 is a blog post, not a page: use `confluence blog write` for a blog post"
                ),
                "{message}"
            );
            assert!(!message.contains("--allow-mismatch"), "{message}");
            assert!(sent.is_empty());
        }
    }

    /// What else would refuse the document is said too, so that following the
    /// advice does not meet it unannounced.
    #[tokio::test]
    async fn the_other_refusals_of_a_blog_posts_document_are_named_with_the_advice() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_read_as_the_other_type(
            &server,
            "12345",
            ConfluenceContentType::Page,
        )
        .await;
        let post = DOCUMENT.replace("page_id: '12345'", "content_type: blogpost\npage_id: '999'");
        let (result, sent) = write_to(server, &post, |_| {}).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "12345 is a blog post, not a page: use `confluence blog write` for a blog post. The \
             document would be refused there too: its `page_id` is 999, not 12345"
        );
        assert!(sent.is_empty());
    }

    /// The same document for a page that is a page keeps its way out, and
    /// costs the extra requests that say what the ID is, only when refused.
    #[tokio::test]
    async fn a_refused_document_for_a_page_still_points_to_allow_mismatch() {
        let server = mock_page("current", 3).await;
        crate::test_support::mount_content_type(&server, "12345", Some("page")).await;
        let post = DOCUMENT.replace(
            "page_id: '12345'",
            "content_type: blogpost\npage_id: '12345'",
        );
        let (result, sent) = write_to(server, &post, |_| {}).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("--allow-mismatch"), "{message}");
        assert!(sent.is_empty());
    }

    /// With no client to ask, the refusal is what there is to say.
    #[tokio::test]
    async fn a_refusal_without_a_client_is_kept() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("'12345'", "'999'")).unwrap();
        let err = command(&file_path)
            .dispatch(ConfluenceContentType::Page, || {
                anyhow::bail!("no credentials")
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("--allow-mismatch"), "{err}");
    }

    #[tokio::test]
    async fn allow_mismatch_writes_another_pages_document() {
        let (result, sent) = write(&DOCUMENT.replace("'12345'", "'999'"), |cmd| {
            cmd.allow_mismatch = true;
        })
        .await;
        result.unwrap();
        assert_eq!(sent[0]["id"], "12345");
        assert_eq!(sent[0]["title"], "My Page");
    }

    #[tokio::test]
    async fn a_jira_document_sends_nothing() {
        let jira = "---\ntype: jira\ninstance: INSTANCE\nkey: PROJ-1\nsummary: S\n---\n\nBody\n";
        let (result, sent) = write(jira, |_| {}).await;
        assert!(result.unwrap_err().to_string().contains("type: jira"));
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_changed_space_sends_nothing() {
        let (result, sent) = write(
            &DOCUMENT.replace("space_key: ENG", "space_key: OPS"),
            |_| {},
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("space_key"));
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_stale_document_sends_nothing() {
        let stale = DOCUMENT.replace("space_key: ENG", "space_key: ENG\nversion: 1");
        for dry_run in [false, true] {
            let (result, sent) = write(&stale, |cmd| cmd.dry_run = dry_run).await;
            let message = result.unwrap_err().to_string();
            assert!(message.contains("Version conflict"), "{message}");
            assert!(message.contains("--ignore-version"), "{message}");
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn the_update_follows_the_documents_version() {
        let current = DOCUMENT.replace("space_key: ENG", "space_key: ENG\nversion: 3");
        let (result, sent) = write(&current, |_| {}).await;
        result.unwrap();
        assert_eq!(sent[0]["version"]["number"], 4);
    }

    #[tokio::test]
    async fn ignore_version_overwrites_the_newer_page() {
        let stale = DOCUMENT.replace("space_key: ENG", "space_key: ENG\nversion: 1");
        let (result, sent) = write(&stale, |cmd| cmd.ignore_version = true).await;
        result.unwrap();
        assert_eq!(sent[0]["version"]["number"], 4);
    }

    #[tokio::test]
    async fn a_draft_is_updated_as_a_draft() {
        let draft = DOCUMENT.replace(
            "space_key: ENG",
            "space_key: ENG\nstatus: draft\nversion: 1",
        );
        let (result, sent) = write_to(mock_page("draft", 1).await, &draft, |_| {}).await;
        result.unwrap();
        assert_eq!(sent[0]["status"], "draft");
        assert_eq!(sent[0]["version"]["number"], 1);
    }

    #[tokio::test]
    async fn a_trashed_page_is_not_written() {
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_page("trashed", 3).await, DOCUMENT, |cmd| {
                cmd.dry_run = dry_run;
                cmd.ignore_version = true;
                cmd.allow_mismatch = true;
            })
            .await;
            let message = result.unwrap_err().to_string();
            assert!(message.contains("is trashed"), "{message}");
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn a_dry_run_compares_with_the_page_and_sends_nothing() {
        let (result, sent) = write(DOCUMENT, |cmd| cmd.dry_run = true).await;
        result.unwrap();
        assert!(sent.is_empty());

        let (result, sent) = write(
            &DOCUMENT.replace("space_key: ENG", "space_key: OPS"),
            |cmd| {
                cmd.dry_run = true;
            },
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("space_key"));
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_document_may_leave_out_instance_title_and_space_key() {
        // As the issue's example has it: no `instance` or `space_key`, and an
        // unquoted page ID.
        let partial = "---\ntype: confluence\ntitle: T\npage_id: 12345\n---\n\nbody\n";
        let (result, sent) = write(partial, |cmd| cmd.dry_run = true).await;
        result.unwrap();
        assert!(sent.is_empty());
        let (result, sent) = write(partial, |_| {}).await;
        result.unwrap();
        assert_eq!(sent[0]["title"], "T");

        // Without a `title`, the page keeps its own.
        let (result, sent) = write("---\ntype: confluence\n---\n\nbody\n", |_| {}).await;
        result.unwrap();
        assert_eq!(sent[0]["title"], "Old");
        assert!(sent[0]["body"]["value"].as_str().unwrap().contains("body"));
    }

    #[tokio::test]
    async fn a_document_without_a_space_key_is_still_checked_for_its_site() {
        let other_site = "---\ntype: confluence\ninstance: https://other.example.net\npage_id: 12345\n---\n\nbody\n";
        let (result, sent) = write(other_site, |_| {}).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("other.example.net"), "{message}");
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_works_without_credentials() {
        // With a title, and without one, when the page's is kept.
        for document in [DOCUMENT, "---\ntype: confluence\n---\n\nbody\n"] {
            let temp_dir = tempfile::tempdir().unwrap();
            let file_path = temp_dir.path().join("page.md");
            fs::write(&file_path, document).unwrap();
            let mut cmd = command(&file_path);
            cmd.dry_run = true;
            cmd.dispatch(ConfluenceContentType::Page, || {
                anyhow::bail!("no credentials")
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn a_dry_run_of_adf_input() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();
        let mut cmd = command(&file_path);
        cmd.format = ConfluenceWriteFormat::Adf;
        cmd.dry_run = true;
        cmd.dispatch(ConfluenceContentType::Page, || {
            anyhow::bail!("no credentials")
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn adf_with_task_items_confluence_stores_without_an_id_is_written_back() {
        // Issue rust-works/jiraiya#312: Confluence returns a task written in
        // storage format without a task id as `"localId": null`.
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"taskList","attrs":{"localId":""},"content":[{"type":"taskItem","attrs":{"state":"TODO","localId":null},"content":[{"type":"text","text":"one"}]},{"type":"taskItem","attrs":{"state":"DONE","localId":null},"content":[{"type":"text","text":"two"}]}]}]}"#;
        let (result, sent) = write(adf_json, |cmd| cmd.format = ConfluenceWriteFormat::Adf).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["body"]["representation"], "atlas_doc_format");
        let body: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        assert_eq!(
            body["content"][0],
            serde_json::json!({"type": "taskList", "attrs": {"localId": ""}, "content": [
                {"type": "taskItem", "attrs": {"state": "TODO", "localId": ""},
                 "content": [{"type": "text", "text": "one"}]},
                {"type": "taskItem", "attrs": {"state": "DONE", "localId": ""},
                 "content": [{"type": "text", "text": "two"}]},
            ]})
        );

        let (result, sent) = write(adf_json, |cmd| {
            cmd.format = ConfluenceWriteFormat::Adf;
            cmd.dry_run = true;
        })
        .await;
        result.unwrap();
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_control_character_confluence_refuses_is_refused_before_any_client_is_built() {
        // Issue #253, for either format and a dry run too.
        let temp_dir = tempfile::tempdir().unwrap();
        let jfm = temp_dir.path().join("page.md");
        fs::write(
            &jfm,
            DOCUMENT.replacen("Page body", "See [docs](<https://example.com/a\u{1}b>).", 1),
        )
        .unwrap();
        let adf = temp_dir.path().join("page.json");
        fs::write(
            &adf,
            r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"docs","marks":[{"type":"link","attrs":{"href":"a\u0001b"}}]}]}]}"#,
        )
        .unwrap();
        for (file, adf_format) in [(&jfm, false), (&adf, true)] {
            for dry_run in [false, true] {
                let mut cmd = command(file);
                if adf_format {
                    cmd.format = ConfluenceWriteFormat::Adf;
                }
                cmd.dry_run = dry_run;
                let err = cmd
                    .dispatch(ConfluenceContentType::Page, || unreachable!())
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains("the link \"docs\" holds U+0001 in its `href`"),
                    "{err}"
                );
            }
        }
    }

    #[tokio::test]
    async fn invalid_adf_nesting_is_rejected_before_any_client_is_built() {
        // Issue #714: when --dry-run is NOT set, the ADF is wrapped in
        // `ValidatedAdfDocument` before a client is built. A body that produces
        // invalid ADF (panel→expand) must short-circuit with a validation error
        // before any env / network is touched.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '12345'\ntitle: Bad\nspace_key: ENG\n---\n\n:::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::\n";
        fs::write(&file_path, content).unwrap();

        let err = command(&file_path)
            .dispatch(ConfluenceContentType::Page, || unreachable!())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    /// A blog post `777` titled "Old" at version 2, published on 2026-11-30,
    /// accepting updates, in a space where the blog posts that hold the title
    /// looked up are `holders`.
    async fn mock_blog_post_among(holders: serde_json::Value) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_blog_title_lookup(&server, "98765", holders).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "id": "777",
                    "title": "Old",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}},
                    "_links": {"webui": "/spaces/ENG/blog/2026/11/30/777/Old"}
                }),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        server
    }

    /// Writes `document` to blog post `777`, returning the result and the
    /// method and path of every write sent.
    async fn write_blog_post(document: &str) -> (Result<()>, Vec<(String, serde_json::Value)>) {
        write_blog_post_among(document, serde_json::json!([]), false).await
    }

    /// [`write_blog_post`] among blog posts `holders` of the title, with
    /// `dry_run`.
    async fn write_blog_post_among(
        document: &str,
        holders: serde_json::Value,
        dry_run: bool,
    ) -> (Result<()>, Vec<(String, serde_json::Value)>) {
        write_to_blog_post(mock_blog_post_among(holders).await, document, dry_run).await
    }

    /// Writes `document` to blog post `777` of `server`.
    async fn write_to_blog_post(
        server: wiremock::MockServer,
        document: &str,
        dry_run: bool,
    ) -> (Result<()>, Vec<(String, serde_json::Value)>) {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("post.md");
        fs::write(&file_path, document.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        cmd.id = "777".to_string();
        cmd.dry_run = dry_run;
        let result = cmd
            .dispatch(ConfluenceContentType::BlogPost, || {
                let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                Ok((client, server.uri()))
            })
            .await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| {
                (
                    format!("{} {}", r.method, r.url.path()),
                    r.body_json().unwrap(),
                )
            })
            .collect();
        (result, sent)
    }

    /// A body anchoring inline comments `a` ("rollout plan") and `b`
    /// ("budget review").
    fn commented_body() -> String {
        let annotation = |id: &str| serde_json::json!([{"type": "annotation", "attrs": {"id": id, "annotationType": "inlineComment"}}]);
        serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "text", "text": "The "},
                {"type": "text", "text": "rollout plan", "marks": annotation("a")}]},
            {"type": "paragraph", "content": [
                {"type": "text", "text": "budget review", "marks": annotation("b")}]}]})
        .to_string()
    }

    /// Serves `path` (a page or blog post) with [`commented_body`], over the
    /// mock already mounted, and its inline comments: 101 on `a`, open, and
    /// 102 on `b`, resolved.
    async fn mount_comments(server: &wiremock::MockServer, path: &str, id: &str, version: u32) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "Old",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": version},
                    "body": {"atlas_doc_format": {"value": commented_body()}},
                    "_links": {"webui": "/spaces/ENG/blog/2026/11/30/777/Old"}
                })),
            )
            .with_priority(1)
            .mount(server)
            .await;
        let comment = |id: &str, status: &str, marker: &str, text: &str| {
            serde_json::json!({
                "id": id,
                "resolutionStatus": status,
                "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
                "properties": {"inlineMarkerRef": marker, "inlineOriginalSelection": text}
            })
        };
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("{path}/inline-comments")))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [
                    comment("101", "open", "a", "rollout plan"),
                    comment("102", "resolved", "b", "budget review"),
                ]}),
            ))
            .mount(server)
            .await;
    }

    /// A page `12345` at version 3 whose body anchors inline comments (see
    /// [`mount_comments`]).
    async fn mock_commented_page() -> wiremock::MockServer {
        let server = mock_page("current", 3).await;
        mount_comments(&server, "/wiki/api/v2/pages/12345", "12345", 3).await;
        server
    }

    /// The paths of the inline-comment listings `server` received.
    async fn comment_listings(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .filter(|path| path.ends_with("/inline-comments"))
            .collect()
    }

    /// A document of [`commented_body`]'s text, without its spans, whose
    /// `comment_markers` is `listed`.
    fn read_before(listed: &str, body: &str) -> String {
        format!(
            "---\ntype: confluence\ninstance: INSTANCE\npage_id: '12345'\ntitle: My Page\n\
             space_key: ENG\ncomment_markers: {listed}\n---\n\n{body}\n"
        )
    }

    const SAME_TEXT: &str = "The rollout plan\n\nbudget review";

    #[tokio::test]
    async fn a_comment_added_since_the_read_keeps_its_highlight() {
        // rust-works/jiraiya#1016: the document never had the spans.
        let document = read_before("[]", SAME_TEXT);
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_commented_page().await, &document, |cmd| {
                cmd.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert_eq!(sent.len(), usize::from(!dry_run), "{sent:?}");
            if let Some(sent) = sent.first() {
                let body = sent["body"]["value"].as_str().unwrap();
                assert!(body.contains(r#""id":"a""#), "{body}");
                assert!(body.contains(r#""id":"b""#), "{body}");
            }
        }
    }

    #[tokio::test]
    async fn blog_write_keeps_a_highlight_added_since_the_read() {
        for dry_run in [false, true] {
            let server = mock_blog_post_among(serde_json::json!([])).await;
            mount_comments(&server, "/wiki/api/v2/blogposts/777", "777", 2).await;
            let document = format!(
                "---\ntype: confluence\ncontent_type: blogpost\npage_id: '777'\n\
                 comment_markers: []\n---\n\n{SAME_TEXT}\n"
            );
            // The title is kept, so the body alone would change nothing.
            let document = document.replace("page_id", "title: New Title\npage_id");
            let (result, sent) = write_to_blog_post(server, &document, dry_run).await;
            result.unwrap();
            assert_eq!(sent.len(), usize::from(!dry_run), "{sent:?}");
            if let Some((_, body)) = sent.first() {
                let body = body["body"]["value"].as_str().unwrap();
                assert!(body.contains(r#""id":"a""#), "{body}");
            }
        }
    }

    #[tokio::test]
    async fn keeping_the_highlights_alone_leaves_nothing_to_write() {
        let server = mock_commented_page().await;
        let document = read_before("[]", SAME_TEXT).replace("title: My Page", "title: Old");
        let (result, sent) = write_to(server, &document, |_| {}).await;
        result.unwrap();
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[tokio::test]
    async fn a_highlight_the_document_had_and_dropped_is_still_refused() {
        for dry_run in [false, true] {
            let document = read_before("[a, b]", SAME_TEXT);
            let (result, sent) = write_to(mock_commented_page().await, &document, |cmd| {
                cmd.dry_run = dry_run;
            })
            .await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("comment 101 on \"rollout plan\")"),
                "{message}"
            );
            assert!(sent.is_empty(), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn a_new_highlight_on_changed_text_is_refused() {
        let document = read_before("[]", "The rollout scheme\n\nbudget review");
        // A span typed back by hand would not be listed, so the advice is to
        // read again.
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_commented_page().await, &document, |cmd| {
                cmd.dry_run = dry_run;
            })
            .await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("added since the document was read, and not kept"),
                "{message}"
            );
            assert!(message.contains("Read the page again"), "{message}");
            assert!(sent.is_empty(), "{sent:?}");
        }
        let (result, sent) = write_to(mock_commented_page().await, &document, |cmd| {
            cmd.detach_comments = true;
        })
        .await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
    }

    #[tokio::test]
    async fn the_list_of_another_page_is_not_used() {
        let document = read_before("[]", SAME_TEXT).replace("page_id: '12345'", "page_id: '1'");
        let (result, sent) = write_to(mock_commented_page().await, &document, |cmd| {
            cmd.allow_mismatch = true;
        })
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("drops the highlight"));
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[tokio::test]
    async fn a_body_that_detaches_an_open_comment_is_refused_even_with_force() {
        // Issue #194: the write detached the comments without a word.
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_commented_page().await, DOCUMENT, |cmd| {
                cmd.dry_run = dry_run;
            })
            .await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with(
                    "Refusing to write page 12345: the new body drops the highlight of 1 open \
                     inline comment (comment 101 on \"rollout plan\")"
                ),
                "{message}"
            );
            assert!(
                message.ends_with("To detach it anyway, pass --detach-comments"),
                "{message}"
            );
            assert!(sent.is_empty(), "dry run {dry_run}: {sent:?}");
        }
    }

    #[tokio::test]
    async fn detach_comments_writes_the_body_that_detaches_them() {
        let server = mock_commented_page().await;
        let (result, sent) = write_to(server, DOCUMENT, |cmd| cmd.detach_comments = true).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0]["body"]["value"]
            .as_str()
            .unwrap()
            .contains("Page body"));

        let server = mock_commented_page().await;
        let (result, sent) = write_to(server, DOCUMENT, |cmd| {
            cmd.detach_comments = true;
            cmd.dry_run = true;
        })
        .await;
        result.unwrap();
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_body_that_keeps_the_spans_lists_no_comments() {
        let server = mock_commented_page().await;
        let kept = DOCUMENT.replace(
            "Page body",
            "The [rollout plan]{annotation-id=\"a\" annotation-type=inlineComment}\n\n\
             [budget review]{annotation-id=\"b\" annotation-type=inlineComment}",
        );
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, kept.replace("INSTANCE", &server.uri())).unwrap();
        command(&file_path)
            .dispatch(ConfluenceContentType::Page, || {
                let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                Ok((client, server.uri()))
            })
            .await
            .unwrap();
        assert!(comment_listings(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_blog_post_body_that_detaches_an_open_comment_is_refused() {
        let server = mock_blog_post_among(serde_json::json!([])).await;
        mount_comments(&server, "/wiki/api/v2/blogposts/777", "777", 2).await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("post.md");
        fs::write(&file_path, BLOG_DOCUMENT.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        cmd.id = "777".to_string();
        let err = cmd
            .dispatch(ConfluenceContentType::BlogPost, || {
                let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                Ok((client, server.uri()))
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Refusing to write blog post 777"),
            "{err}"
        );
        assert_eq!(
            comment_listings(&server).await,
            ["/wiki/api/v2/blogposts/777/inline-comments"]
        );
    }

    /// The page's document with an inline file and an image whose
    /// attachments Confluence cannot find, as `confluence read` shows them
    /// once the attachments are in the trash.
    const UNKNOWN_INLINE: &str = "See :media-inline[]{id=UNKNOWN_MEDIA_ID collection=} here.\n";
    const UNKNOWN_IMAGE: &str = "![](){type=file id=UNKNOWN_MEDIA_ID collection=}\n";

    #[tokio::test]
    async fn unmatchable_unknown_media_are_refused_without_writing_or_fetching_storage() {
        for media in [UNKNOWN_INLINE, UNKNOWN_IMAGE] {
            let document = DOCUMENT.replace("Page body\n", media);
            for dry_run in [false, true] {
                let server = mock_page("current", 3).await;
                let temp_dir = tempfile::tempdir().unwrap();
                let file_path = temp_dir.path().join("page.md");
                fs::write(&file_path, document.replace("INSTANCE", &server.uri())).unwrap();
                let mut cmd = command(&file_path);
                cmd.dry_run = dry_run;
                let err = cmd
                    .dispatch(ConfluenceContentType::Page, || {
                        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                        Ok((client, server.uri()))
                    })
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.starts_with("Refusing to write page 12345: its body holds an "),
                    "{err}"
                );
                assert!(err.contains("`UNKNOWN_ATTACHMENT`"), "{err}");
                assert!(
                    err.ends_with("To unlink it anyway, pass --unlink-media"),
                    "{err}"
                );
                // Only `get_content` ran: no storage read, conversion POST or PUT.
                let received = server.received_requests().await.unwrap();
                assert!(!received.is_empty());
                assert!(
                    received
                        .iter()
                        .all(|r| r.method == wiremock::http::Method::GET
                            && r.url.query() != Some("body-format=storage")),
                    "{received:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn unchanged_and_edited_writes_rebuild_unresolved_media_from_storage() {
        let stored_adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "See "},
                    {"type": "mediaInline", "attrs": {
                        "id": "UNKNOWN_MEDIA_ID", "collection": "", "__fileName": "cross.txt"
                    }},
                    {"type": "text", "text": " here."}
                ]},
                {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                    {"type": "media", "attrs": {
                        "type": "file", "id": "UNKNOWN_MEDIA_ID", "collection": "",
                        "__fileMimeType": "image/png"
                    }}
                ]}
            ]
        });
        let storage_xml = concat!(
            "<p>See <ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
            "<ri:attachment ri:filename=\"cross.txt\" ri:version-at-save=\"1\">",
            "<ri:page ri:space-key=\"DOCS\" ri:content-title=\"Specs\" />",
            "</ri:attachment>",
            "</ac:parameter></ac:structured-macro> here.</p>",
            "<ac:image><ri:attachment ri:filename=\"diagram.png\" ri:version-at-save=\"2\" /></ac:image>",
        );
        let server =
            mock_page_holding("My Page", &stored_adf, "current", 3, serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("body-format", "storage"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "My Page",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 3},
                    "body": {"storage": {"representation": "storage", "value": storage_xml}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/contentbody/convert/async/storage",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"asyncId": "w-conv"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/contentbody/convert/async/w-conv",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "COMPLETED",
                "representation": "storage",
                "value": concat!(
                    "<p>Updated intro.</p>",
                    "<p>See <ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
                    "<ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" />",
                    "</ac:parameter></ac:structured-macro> here.</p>",
                    "<ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>",
                )
            })))
            .mount(&server)
            .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let make = || {
            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
            Ok((client, server.uri()))
        };

        // 1. Unchanged write is skipped cleanly without sending POST or PUT.
        let unchanged_md = DOCUMENT
            .replace("INSTANCE", &server.uri())
            .replace("Page body\n", &format!("{UNKNOWN_INLINE}\n{UNKNOWN_IMAGE}"));
        let unchanged_path = temp_dir.path().join("unchanged.md");
        fs::write(&unchanged_path, &unchanged_md).unwrap();
        command(&unchanged_path)
            .dispatch(ConfluenceContentType::Page, make)
            .await
            .unwrap();
        assert!(!server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method != wiremock::http::Method::GET));

        // 2. Online dry-run of an edited write validates against storage
        // without sending POST or PUT.
        let edited_md = unchanged_md.replace("---\n\nSee ", "---\n\nUpdated intro.\n\nSee ");
        let edited_path = temp_dir.path().join("edited.md");
        fs::write(&edited_path, &edited_md).unwrap();
        let mut dry = command(&edited_path);
        dry.dry_run = true;
        dry.dispatch(ConfluenceContentType::Page, make)
            .await
            .unwrap();
        assert!(!server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method != wiremock::http::Method::GET));

        // 3. Confirmed write (exercising post-prompt `recheck_write_with_media`)
        // converts ADF to storage, splices both `<ri:attachment>` elements, and
        // `PUT`s `representation: "storage"`.
        let mut confirmed = command(&edited_path);
        confirmed.force = false;
        confirmed
            .dispatch_asking(
                ConfluenceContentType::Page,
                make,
                &|_, _| Ok(true),
                |_: &str| Ok(true),
            )
            .await
            .unwrap();
        let puts: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0]["body"]["representation"], "storage");
        let put_storage = puts[0]["body"]["value"].as_str().unwrap();
        assert!(put_storage.contains(
            "<ri:attachment ri:filename=\"cross.txt\" ri:version-at-save=\"1\"><ri:page ri:space-key=\"DOCS\" ri:content-title=\"Specs\" /></ri:attachment>"
        ));
        assert!(put_storage
            .contains("<ri:attachment ri:filename=\"diagram.png\" ri:version-at-save=\"2\" />"));
        assert!(!put_storage.contains("UNKNOWN_ATTACHMENT"));
    }

    #[tokio::test]
    async fn unlink_media_writes_media_confluence_cannot_find() {
        let document =
            DOCUMENT.replace("Page body\n", &format!("{UNKNOWN_INLINE}\n{UNKNOWN_IMAGE}"));
        let (result, sent) = write(&document, |cmd| cmd.unlink_media = true).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        let body: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        assert_eq!(body["content"][0]["content"][1]["type"], "mediaInline");
        assert_eq!(
            body["content"][0]["content"][1]["attrs"]["id"],
            "UNKNOWN_MEDIA_ID"
        );
        assert_eq!(body["content"][1]["type"], "mediaSingle");
        assert_eq!(
            body["content"][1]["content"][0]["attrs"]["id"],
            "UNKNOWN_MEDIA_ID"
        );

        let (result, sent) = write(&document, |cmd| {
            cmd.unlink_media = true;
            cmd.dry_run = true;
        })
        .await;
        result.unwrap();
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn unlink_media_dry_run_works_without_credentials() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("Page body\n", UNKNOWN_IMAGE)).unwrap();
        let mut cmd = command(&file_path);
        cmd.dry_run = true;
        cmd.unlink_media = true;
        cmd.dispatch(ConfluenceContentType::Page, no_credentials)
            .await
            .unwrap();
    }

    /// A client factory for a machine with no credentials.
    fn no_credentials() -> Result<(AtlassianClient, String)> {
        anyhow::bail!("no credentials")
    }

    #[tokio::test]
    async fn adf_media_confluence_cannot_find_are_refused_by_name() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"mediaInline","attrs":{"id":"UNKNOWN_MEDIA_ID","collection":"","__fileName":"notes.txt"}}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();
        let mut cmd = command(&file_path);
        cmd.format = ConfluenceWriteFormat::Adf;
        cmd.dry_run = true;
        let err = cmd
            .dispatch(ConfluenceContentType::Page, no_credentials)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("its body holds an inline file named \"notes.txt\" whose attachment"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_blog_post_with_media_confluence_cannot_find_is_refused() {
        let document = BLOG_DOCUMENT.replace("Post body\n", UNKNOWN_IMAGE);
        let (result, sent) = write_blog_post(&document).await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.starts_with("Refusing to write blog post 777: its body holds an image whose"),
            "{err}"
        );
        assert!(err.contains("read the blog post again"), "{err}");
        assert!(sent.is_empty());
    }

    const BLOG_DOCUMENT: &str = "---\ntype: confluence\ncontent_type: blogpost\ninstance: INSTANCE\npage_id: '777'\ntitle: New Title\nspace_key: ENG\nversion: 2\n---\n\nPost body\n";

    #[tokio::test]
    async fn a_blog_posts_document_is_put_to_the_blog_post() {
        let (result, sent) = write_blog_post(BLOG_DOCUMENT).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "PUT /wiki/api/v2/blogposts/777");
        assert_eq!(sent[0].1["title"], "New Title");
        assert_eq!(sent[0].1["version"]["number"], 3);
        assert!(sent[0].1["body"]["value"]
            .as_str()
            .unwrap()
            .contains("Post body"));
    }

    #[tokio::test]
    async fn a_blog_post_is_not_renamed_to_a_title_held_on_its_date() {
        let holders = serde_json::json!([
            crate::test_support::dated_blog_post("554", "new title", "2026/11/29"),
            crate::test_support::dated_blog_post("555", "NEW TITLE", "2026/11/30"),
        ]);
        for dry_run in [true, false] {
            let (result, sent) =
                write_blog_post_among(BLOG_DOCUMENT, holders.clone(), dry_run).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with(
                    "The title \"New Title\" is taken in space ENG on 2026-11-30: blog post 555"
                ),
                "{message}"
            );
            assert!(sent.is_empty());
        }
        // A title held only on another date is free.
        let (result, sent) = write_blog_post_among(
            BLOG_DOCUMENT,
            serde_json::json!([crate::test_support::dated_blog_post(
                "554",
                "New Title",
                "2026/11/29"
            )]),
            false,
        )
        .await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
    }

    #[tokio::test]
    async fn a_pages_document_is_not_written_to_a_blog_post() {
        let document = DOCUMENT.replace("'12345'", "'777'");
        let (result, sent) = write_blog_post(&document).await;
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("Refusing to write blog post 777"),
            "{message}"
        );
        assert!(message.contains("it is a page's document"), "{message}");
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_blog_posts_document_is_not_written_to_a_page() {
        let document = BLOG_DOCUMENT.replace("'777'", "'12345'");
        let (result, sent) = write(&document, |_| {}).await;
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("Refusing to write page 12345"),
            "{message}"
        );
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn the_other_content_types_id_names_the_command_that_writes_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.md");
        fs::write(&file_path, "---\ntype: confluence\n---\n\nA body\n").unwrap();
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for dry_run in [false, true] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let mut cmd = command(&file_path);
                cmd.id = "777".to_string();
                cmd.dry_run = dry_run;
                let uri = server.uri();
                let err = cmd
                    .dispatch(asked, || {
                        Ok((AtlassianClient::new(&uri, "u@t.com", "tok")?, uri.clone()))
                    })
                    .await
                    .unwrap_err();
                assert_eq!(
                    err.to_string(),
                    other_type_hint("777", asked, WRITE_CLI),
                    "dry run: {dry_run}"
                );
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    /// Neither write command takes a rendered read of a page, and none gets as
    /// far as building a client.
    #[tokio::test]
    async fn a_rendered_read_is_never_written() {
        use crate::atlassian::confluence_rendered::RenderedContent;

        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("rendered.md");
        let file = path.to_str().unwrap();
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let document = RenderedContent {
                content_type,
                id: "12345".to_string(),
                title: "Title".to_string(),
                space_key: "SPACE".to_string(),
                status: "current".to_string(),
                version: Some(1),
                parent_id: None,
                html: "<p>Included text</p>".to_string(),
            }
            .to_document("https://example.atlassian.net")
            .unwrap();
            // Whole, and without its frontmatter.
            let body = document.split_once("\n---\n").unwrap().1.to_string();
            for input in [document, body] {
                std::fs::write(&path, &input).unwrap();
                for format in [ConfluenceWriteFormat::Jfm, ConfluenceWriteFormat::Adf] {
                    for flags in [&["--force"][..], &["--dry-run"], &["--allow-mismatch"]] {
                        let mut command = WriteCommand::try_parse_from(
                            ["write", "12345", file].iter().chain(flags),
                        )
                        .unwrap();
                        command.format = format;

                        let error = command
                            .dispatch(content_type, || anyhow::bail!("a client was built"))
                            .await
                            .unwrap_err();

                        let message = format!("{error:#}");
                        assert!(
                            message.contains("rendered, read-only view"),
                            "{message}\n{input}"
                        );
                    }
                }
            }
        }
    }

    /// Writes [`DOCUMENT`] to page 12345, or [`BLOG_DOCUMENT`] to blog post
    /// 777, asking first, with an inline comment added while it asks. Returns
    /// the result and the numbers of comment listings and updates.
    async fn write_document_commented_while_asking(
        content_type: ConfluenceContentType,
        other_document: Option<&str>,
        adjust: impl FnOnce(&mut WriteCommand),
    ) -> (Result<()>, usize, Vec<serde_json::Value>) {
        let (server, id, document, version) = match content_type {
            ConfluenceContentType::Page => (mock_page("current", 3).await, "12345", DOCUMENT, 3),
            ConfluenceContentType::BlogPost => (
                mock_blog_post_among(serde_json::json!([])).await,
                "777",
                BLOG_DOCUMENT,
                2,
            ),
        };
        let document = other_document.unwrap_or(document);
        let asked = Arc::new(AtomicBool::new(false));
        crate::test_support::mount_comment_added_once(
            &server,
            content_type.collection(),
            id,
            ("Old", "98765", version),
            &serde_json::json!({"version": 1, "type": "doc", "content": []}),
            &asked,
        )
        .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("content.md");
        fs::write(&file_path, document.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        cmd.id = id.to_string();
        cmd.force = false;
        adjust(&mut cmd);

        let result = cmd
            .dispatch_asking(
                content_type,
                || {
                    let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                    Ok((client, server.uri()))
                },
                &|_, _| Ok(true),
                |_: &str| {
                    asked.store(true, Ordering::SeqCst);
                    Ok(true)
                },
            )
            .await;
        (
            result,
            crate::test_support::comment_listing_count(&server).await,
            crate::test_support::put_bodies(&server).await,
        )
    }

    async fn write_commented_while_asking(
        content_type: ConfluenceContentType,
        adjust: impl FnOnce(&mut WriteCommand),
    ) -> (Result<()>, usize, usize) {
        let (result, listings, sent) =
            write_document_commented_while_asking(content_type, None, adjust).await;
        (result, listings, sent.len())
    }

    #[tokio::test]
    async fn a_comment_added_while_the_prompt_waits_keeps_its_highlight() {
        let document = read_before("[]", "rollout plan");
        let (result, _, sent) = write_document_commented_while_asking(
            ConfluenceContentType::Page,
            Some(&document),
            |_| {},
        )
        .await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].to_string().contains("annotation"), "{}", sent[0]);
    }

    #[tokio::test]
    async fn a_comment_added_while_the_prompt_waits_is_not_detached() {
        // Issue rust-works/jiraiya#651: the comments were only checked before the question.
        for (content_type, target) in [
            (ConfluenceContentType::Page, "page 12345"),
            (ConfluenceContentType::BlogPost, "blog post 777"),
        ] {
            let (result, listings, updates) =
                write_commented_while_asking(content_type, |_| {}).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with(&format!(
                    "Refusing to write {target}: the new body drops the highlight of 1 open \
                     inline comment (comment 101 on \"rollout plan\")"
                )),
                "{message}"
            );
            assert!(
                message.ends_with("To detach it anyway, pass --detach-comments"),
                "{message}"
            );
            assert_eq!((listings, updates), (1, 0));
        }
    }

    #[tokio::test]
    async fn detach_comments_detaches_a_comment_added_while_the_prompt_waits() {
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let (result, listings, updates) =
                write_commented_while_asking(content_type, |cmd| cmd.detach_comments = true).await;
            result.unwrap();
            assert_eq!((listings, updates), (1, 1));
        }
    }

    #[tokio::test]
    async fn a_forced_write_does_not_look_for_a_comment_added_meanwhile() {
        let (result, listings, updates) =
            write_commented_while_asking(ConfluenceContentType::Page, |cmd| cmd.force = true).await;
        result.unwrap();
        assert_eq!((listings, updates), (0, 1));
    }

    /// Writes [`DOCUMENT`] to draft page 12345, asking first and answering
    /// `y`, with the draft read as `meanwhile` (status, title, body) while it
    /// asks. Returns the result and the number of updates sent.
    async fn write_draft_asking(
        meanwhile: Option<(&str, &str, serde_json::Value)>,
        force: bool,
    ) -> (Result<()>, usize) {
        let server = mock_page("draft", 1).await;
        let asked = Arc::new(AtomicBool::new(false));
        if let Some((status, title, body)) = meanwhile {
            let read =
                crate::test_support::content_answer("12345", "98765", (status, 1), title, &body);
            crate::test_support::mount_content_changed_once(
                &server, "pages", "12345", read, &asked,
            )
            .await;
        }
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        cmd.force = force;
        let result = cmd
            .dispatch_asking(
                ConfluenceContentType::Page,
                || {
                    let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                    Ok((client, server.uri()))
                },
                &|_, _| Ok(true),
                |_: &str| {
                    asked.store(true, Ordering::SeqCst);
                    Ok(true)
                },
            )
            .await;
        (result, crate::test_support::put_bodies(&server).await.len())
    }

    #[tokio::test]
    async fn a_draft_page_saved_while_the_prompt_waits_is_not_written_over() {
        // Issue rust-works/jiraiya#663: a draft stays at version 1.
        let saved = crate::test_support::paragraph_body("Saved meanwhile.");
        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
        for (title, body, changed) in [
            ("Old", saved.clone(), "its body"),
            ("Newer", empty, "its title (now \"Newer\")"),
            ("Newer", saved, "its title (now \"Newer\") and its body"),
        ] {
            let (result, updates) = write_draft_asking(Some(("draft", title, body)), false).await;
            let message = result.unwrap_err().to_string();
            assert!(
                message.starts_with(&format!(
                    "Refusing to write draft page 12345: {changed} changed since the write was \
                     planned"
                )),
                "{message}"
            );
            assert_eq!(updates, 0);
        }
    }

    #[tokio::test]
    async fn a_draft_published_while_the_prompt_waits_is_not_written_over() {
        // Publishing leaves it at version 1.
        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
        let (result, updates) = write_draft_asking(Some(("current", "Old", empty)), false).await;
        let message = result.unwrap_err().to_string();
        assert!(
            message.starts_with(
                "Refusing to write page 12345: it was a draft when the write was planned, and \
                 has been published since"
            ),
            "{message}"
        );
        assert_eq!(updates, 0);
    }

    #[tokio::test]
    async fn a_draft_left_alone_while_the_prompt_waits_is_written() {
        let (result, updates) = write_draft_asking(None, false).await;
        result.unwrap();
        assert_eq!(updates, 1);
    }

    #[tokio::test]
    async fn a_forced_write_of_a_draft_does_not_read_it_again() {
        let saved = crate::test_support::paragraph_body("Saved meanwhile.");
        let (result, updates) = write_draft_asking(Some(("draft", "Old", saved)), true).await;
        result.unwrap();
        assert_eq!(updates, 1);
    }

    /// Writes [`DOCUMENT`] to published page 12345 at version 3, a live doc
    /// when `live`, asking first and answering `y`, with the title and body in
    /// `meanwhile` published at that version while it asks. Returns the result
    /// and the number of updates sent.
    async fn write_published_asking(
        live: bool,
        meanwhile: Option<(&str, serde_json::Value)>,
        force: bool,
    ) -> (Result<()>, usize) {
        use crate::test_support::{as_live_doc, content_answer};

        let server = mock_page("current", 3).await;
        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
        let read = |title: &str, body: &serde_json::Value| {
            let answer = content_answer("12345", "98765", ("current", 3), title, body);
            if live {
                as_live_doc(answer)
            } else {
                answer
            }
        };
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param_is_missing("get-draft"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(read("Old", &empty)))
            .with_priority(3)
            .mount(&server)
            .await;
        let asked = Arc::new(AtomicBool::new(false));
        if let Some((title, body)) = meanwhile {
            // The editor's draft holds what has been published, so only the
            // content tells of the change.
            crate::test_support::mount_editor_draft_once(
                &server, "pages", "12345", title, &body, &asked,
            )
            .await;
            crate::test_support::mount_content_changed_once(
                &server,
                "pages",
                "12345",
                read(title, &body),
                &asked,
            )
            .await;
        }
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        cmd.force = force;
        let result = cmd
            .dispatch_asking(
                ConfluenceContentType::Page,
                || {
                    let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                    Ok((client, server.uri()))
                },
                &|_, _| Ok(true),
                |_: &str| {
                    asked.store(true, Ordering::SeqCst);
                    Ok(true)
                },
            )
            .await;
        (result, crate::test_support::put_bodies(&server).await.len())
    }

    #[tokio::test]
    async fn a_live_doc_edited_while_the_prompt_waits_is_not_written_over() {
        // Issue rust-works/jiraiya#736: the version stays as it was.
        let typed = crate::test_support::paragraph_body("Typed meanwhile.");
        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
        for (title, body, changed) in [
            ("Old", typed.clone(), "its body"),
            ("Newer", empty, "its title (now \"Newer\")"),
            ("Newer", typed, "its title (now \"Newer\") and its body"),
        ] {
            let (result, updates) = write_published_asking(true, Some((title, body)), false).await;
            let message = result.unwrap_err().to_string();
            assert_eq!(
                message,
                format!(
                    "Refusing to write page 12345: {changed} changed since the write was \
                     planned, at the same version. It is a live doc, whose editor can \
                     publish what is typed without a new version, so no version conflict \
                     shows this, and the write was not planned on the page as it is now. \
                     Nothing was written: read the page again, then make the change on \
                     that reading"
                )
            );
            assert_eq!(updates, 0);
        }
    }

    #[tokio::test]
    async fn a_live_doc_left_alone_a_page_and_a_forced_write_are_written() {
        let typed = || crate::test_support::paragraph_body("Typed meanwhile.");
        for (live, meanwhile, force) in [
            (true, None, false),
            // A page has its version to tell of a change.
            (false, Some(("Old", typed())), false),
            // Nothing was asked, so nothing is held to an earlier reading.
            (true, Some(("Old", typed())), true),
        ] {
            let (result, updates) = write_published_asking(live, meanwhile, force).await;
            result.unwrap();
            assert_eq!(updates, 1, "live {live}, force {force}");
        }
    }

    #[tokio::test]
    async fn a_document_read_from_a_live_doc_is_not_written_over_later_edits() {
        // Issue rust-works/jiraiya#736: the document is at the live doc's
        // version, and its digest alone tells that it is out of date.
        let typed = crate::test_support::paragraph_body("Typed since.");
        let digest = crate::atlassian::adf_compare::held_digest(
            Some("Old"),
            Some(&serde_json::json!({"version": 1, "type": "doc", "content": []})),
            "12345",
        );
        let document = DOCUMENT
            .replace("title: My Page", &format!("title: Old\ndigest: {digest}"))
            .replace("space_key: ENG", "space_key: ENG\nversion: 3");
        for (ignore_version, dry_run) in [(false, false), (false, true), (true, false)] {
            let server = mock_page("current", 3).await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param_is_missing("get-draft"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    crate::test_support::as_live_doc(crate::test_support::content_answer(
                        "12345",
                        "98765",
                        ("current", 3),
                        "Old",
                        &typed,
                    )),
                ))
                .with_priority(3)
                .mount(&server)
                .await;
            crate::test_support::mount_editor_draft(&server, "pages", "12345", "Old", &typed).await;
            let (result, updates) = write_to(server, &document, |cmd| {
                cmd.ignore_version = ignore_version;
                cmd.dry_run = dry_run;
            })
            .await;
            if ignore_version {
                result.unwrap();
                assert_eq!(updates.len(), 1);
            } else {
                let message = result.unwrap_err().to_string();
                assert!(
                    message.starts_with("Stale document: the title or body of page 12345"),
                    "{message}"
                );
                assert!(message.ends_with("pass --ignore-version"), "{message}");
                assert!(updates.is_empty(), "{updates:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_message_is_stored_with_the_new_version() {
        // Issue rust-works/jiraiya#509.
        let (result, sent) = write(DOCUMENT, |cmd| cmd.message = Some("Why".to_string())).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["version"]["message"], "Why");
    }

    #[tokio::test]
    async fn a_message_writes_a_document_that_changes_nothing() {
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_unchanged_page().await, DOCUMENT, |cmd| {
                cmd.message = Some("Reviewed".to_string());
                cmd.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert_eq!(sent.len(), usize::from(!dry_run), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn a_message_confluence_makes_no_version_for_does_not_fail_the_write() {
        let server = mock_unchanged_page().await;
        crate::test_support::mount_kept_version(&server, "pages", "12345", 3).await;
        let (result, sent) = write_to(server, DOCUMENT, |cmd| {
            cmd.message = Some("Reviewed".to_string());
        })
        .await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
    }

    #[tokio::test]
    async fn a_draft_is_written_with_the_message_it_does_not_keep() {
        for dry_run in [false, true] {
            let (result, sent) = write_to(mock_page("draft", 1).await, DOCUMENT, |cmd| {
                cmd.message = Some("Why".to_string());
                cmd.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert_eq!(sent.len(), usize::from(!dry_run), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn a_message_does_not_write_a_draft_that_changes_nothing() {
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Page body"}]}
        ]});
        for dry_run in [false, true] {
            let server =
                mock_page_holding("My Page", &body, "draft", 1, serde_json::json!([])).await;
            let (result, sent) = write_to(server, DOCUMENT, |cmd| {
                cmd.message = Some("Why".to_string());
                cmd.dry_run = dry_run;
            })
            .await;
            result.unwrap();
            assert!(sent.is_empty(), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn a_confirmed_write_with_a_message_sends_it() {
        let server = mock_page("current", 3).await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        fs::write(&file_path, DOCUMENT.replace("INSTANCE", &server.uri())).unwrap();
        let mut cmd = command(&file_path);
        cmd.force = false;
        cmd.message = Some("Why".to_string());
        cmd.dispatch_asking(
            ConfluenceContentType::Page,
            || {
                let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                Ok((client, server.uri()))
            },
            &|_, _| Ok(true),
            |_: &str| Ok(true),
        )
        .await
        .unwrap();
        let sent = crate::test_support::put_bodies(&server).await;
        assert_eq!(sent[0]["version"]["message"], "Why");
    }

    #[tokio::test]
    async fn a_blank_message_is_refused_and_nothing_is_sent() {
        let (result, sent) = write(DOCUMENT, |cmd| cmd.message = Some(" ".to_string())).await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("is blank"), "{err}");
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[tokio::test]
    async fn offline_dry_run_allow_mismatch_checks_borrowed_references() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("other.md");
        fs::write(
            &file_path,
            "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '99999'\ntitle: Borrowed\nspace_key: ENG\n---\n\n\
             [note]{annotation-id=\"ann-1\" annotation-type=inlineComment}\n\n\
             ![img](){type=file id=file-1 collection=contentId-99999}\n",
        )
        .unwrap();
        let mut cmd = command(&file_path);
        cmd.dry_run = true;
        cmd.allow_mismatch = true;
        cmd.dispatch(ConfluenceContentType::Page, || {
            Err(anyhow::anyhow!("no credentials"))
        })
        .await
        .unwrap();
    }

    // ── --upload-images (issues #889 and #891) ──────────────────────

    use crate::atlassian::warnings;
    use crate::test_support::image_upload::{self, body_file, writes, INVALID_BODY};

    /// The frontmatter of a document of page `12345`.
    const FRONTMATTER: &str = "---\ntype: confluence\ninstance: INSTANCE\npage_id: '12345'\ntitle: My Page\nspace_key: ENG\n---\n\n";

    /// What a `confluence write --upload-images` of a body did.
    struct Uploading {
        result: Result<()>,
        writes: Vec<String>,
        asked_to_upload: bool,
        questions: Vec<String>,
        warnings: Vec<String>,
        notes: Vec<String>,
    }

    /// Writes `content` with `--upload-images`, saying yes to the upload and
    /// `answer` to the write, or with `--force` when there is no `answer`.
    async fn write_uploading(content: &str, answer: Option<bool>) -> Uploading {
        let server = image_upload::confluence().await;
        let (_dir, file) = body_file(&content.replace("INSTANCE", &server.uri()));
        let mut cmd = command(std::path::Path::new(&file));
        cmd.upload_images = true;
        cmd.force = answer.is_none();

        let asked = AtomicBool::new(false);
        let approve = |_: &str, _: &[std::path::PathBuf]| {
            asked.store(true, Ordering::SeqCst);
            Ok(true)
        };
        let mut questions = Vec::new();
        let (result, warnings, notes) =
            Box::pin(warnings::collect_with_notes(cmd.dispatch_asking(
                ConfluenceContentType::Page,
                || {
                    let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                    Ok((client, server.uri()))
                },
                &approve,
                |question| {
                    questions.push(question.to_string());
                    Ok(answer.unwrap_or(false))
                },
            )))
            .await;
        Uploading {
            result,
            writes: writes(&server).await,
            asked_to_upload: asked.load(Ordering::SeqCst),
            questions,
            warnings,
            notes,
        }
    }

    /// A refusal of `content` that says `why`, with nothing asked or uploaded.
    async fn assert_refused_before_uploading(content: &str, why: &str) {
        for answer in [None, Some(true)] {
            let written = Box::pin(write_uploading(content, answer)).await;
            let err = format!("{:#}", written.result.unwrap_err());
            assert!(err.contains(why), "{err}");
            assert!(written.writes.is_empty(), "{:?}", written.writes);
            assert!(!written.asked_to_upload);
            assert!(written.notes.is_empty(), "{:?}", written.notes);
        }
    }

    /// The error of an upload that fails part way names the files it left on
    /// the page.
    #[tokio::test]
    async fn a_failed_upload_names_the_files_it_left_on_the_page() {
        let server = image_upload::confluence().await;
        image_upload::refuse_upload_of(&server, "b.png").await;
        let content = format!("{FRONTMATTER}![s](shot.png)\n\n![b](b.png)\n");
        let (dir, file) = body_file(&content.replace("INSTANCE", &server.uri()));
        std::fs::write(dir.path().join("b.png"), b"png").unwrap();
        let mut cmd = command(std::path::Path::new(&file));
        cmd.upload_images = true;
        cmd.force = true;

        let result = Box::pin(cmd.dispatch_asking(
            ConfluenceContentType::Page,
            || {
                let client = AtlassianClient::new(&server.uri(), "user@test.com", "token")?;
                Ok((client, server.uri()))
            },
            &|_, _| Ok(true),
            |_| Ok(true),
        ))
        .await;

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("shot.png (id att1)"), "{err}");
        assert!(err.contains("refused by the site"), "{err}");
        assert_eq!(writes(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn a_body_without_frontmatter_uploads_nothing() {
        assert_refused_before_uploading("![s](shot.png)\n", "frontmatter").await;
    }

    #[tokio::test]
    async fn a_body_that_fails_validation_uploads_nothing() {
        let content = format!("{FRONTMATTER}![s](shot.png)\n\n{INVALID_BODY}\n");
        assert_refused_before_uploading(&content, "expand").await;
    }

    #[tokio::test]
    async fn a_document_for_another_page_uploads_nothing() {
        let content = FRONTMATTER.replace("'12345'", "'999'") + "![s](shot.png)\n";
        assert_refused_before_uploading(&content, "999").await;
    }

    #[tokio::test]
    async fn a_stale_document_uploads_nothing() {
        let content = FRONTMATTER.replace("space_key: ENG", "space_key: ENG\nversion: 2")
            + "![s](shot.png)\n";
        assert_refused_before_uploading(&content, "--ignore-version").await;
    }

    #[tokio::test]
    async fn a_declined_write_was_told_of_the_upload_that_stays() {
        let content = format!("{FRONTMATTER}![s](shot.png)\n");
        let written = Box::pin(write_uploading(&content, Some(false))).await;
        written.result.unwrap();
        assert!(written.asked_to_upload);
        assert_eq!(
            written.writes,
            ["POST /wiki/rest/api/content/12345/child/attachment"]
        );
        assert_eq!(written.questions.len(), 1, "{:?}", written.questions);
        assert!(
            written.questions[0].contains(
                "1 image(s) were already uploaded to page 12345 and will stay there if you answer no"
            ),
            "{}",
            written.questions[0]
        );
    }

    #[tokio::test]
    async fn a_successful_upload_is_a_note_and_no_warning() {
        let content = format!("{FRONTMATTER}![s](shot.png)\n");
        let written = Box::pin(write_uploading(&content, None)).await;
        written.result.unwrap();
        assert_eq!(
            written.writes,
            [
                "POST /wiki/rest/api/content/12345/child/attachment",
                "PUT /wiki/api/v2/pages/12345",
            ]
        );
        assert!(written.warnings.is_empty(), "{:?}", written.warnings);
        assert_eq!(
            written.notes,
            ["Uploaded 1 image(s) to page 12345: shot.png (id att1)"]
        );
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    /// Writes the raw ADF `body` to a page holding `stored`.
    async fn write_adf(
        stored: &serde_json::Value,
        body: &serde_json::Value,
        dry_run: bool,
    ) -> (Result<()>, Vec<serde_json::Value>) {
        let server = mock_page_holding("Old", stored, "current", 3, serde_json::json!([])).await;
        write_to(server, &body.to_string(), |cmd| {
            cmd.format = ConfluenceWriteFormat::Adf;
            cmd.dry_run = dry_run;
        })
        .await
    }

    #[tokio::test]
    async fn a_raw_body_adding_an_attachment_image_is_not_sent() {
        let empty = serde_json::json!({"version": 1, "type": "doc", "content": []});
        let broken = crate::test_support::broken_image_body();
        for dry_run in [false, true] {
            let (result, sent) = write_adf(&empty, &broken, dry_run).await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("`attachment:a.png`"), "{err}");
            assert!(sent.is_empty(), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn a_raw_body_keeps_the_attachment_image_the_page_holds() {
        let stored = crate::test_support::broken_image_body();
        let mut body = stored.clone();
        body["content"][2]["content"][0]["text"] = serde_json::json!("Changed.");
        let (result, sent) = write_adf(&stored, &body, false).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        let written: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        assert_eq!(
            written["content"][0]["content"][0]["attrs"]["url"],
            "attachment:a.png"
        );
    }
}
