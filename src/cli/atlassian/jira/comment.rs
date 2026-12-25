//! CLI commands for JIRA issue comments.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_patch::{PatchEdit, SectionSelector};
use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::comment_body::{check_comment_body, render_comment_body_jfm};
use crate::atlassian::confluence_media::OnUnknownMedia;
use crate::atlassian::content_patch::{
    hold_to_read_for, OnChangedSection, PatchChecks, PatchProduct,
};
use crate::atlassian::convert::adf_to_markdown;
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::OnDetach;
use crate::atlassian::jira_api::{jira_content_item, JiraCommentApi};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_types::{JiraComment, JiraVisibility, JiraVisibilityChange};
use crate::atlassian::media_embed::{has_embeddable_images, ApproveUploads, JiraAttachmentStore};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::section_view::{refuse_view, JiraSectionTarget};
use crate::cli::atlassian::format::{
    print_listing, Cell, ContentFormat, JiraContentFormat, Listing, OutputFormat, Table, WikiFormat,
};
use crate::cli::atlassian::helpers::{
    ask_on_terminal, confirm_uploads, create_client, embed_input_images, input_name, output_text,
    read_input, NO_NOTIFY_UPLOAD_HELP, UPLOAD_IMAGES_HELP,
};
use crate::cli::atlassian::jira::comment_audience::NewComment;
use crate::cli::atlassian::jira::visibility::{
    self, check_visibility_applied, Caller, RestrictedItem, VisibilityArgs, VisibilityEditArgs,
};
use crate::cli::atlassian::jira::wiki;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::patch::{embed_and_run_patch, PatchArgs};
use crate::cli::atlassian::section::{output_section_for, PlainSectionArgs};
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_eprintln, safe_println, safe_writeln, Document};

/// Manages comments on a JIRA issue.
#[derive(Parser)]
pub struct CommentCommand {
    /// The comment subcommand to execute.
    #[command(subcommand)]
    pub command: CommentSubcommands,
}

/// Comment subcommands.
#[derive(Subcommand)]
pub enum CommentSubcommands {
    /// Lists comments on a JIRA issue (mirrors the `jira_comment` MCP tool with `action: list`).
    ///
    /// The table names each comment's author; JSON and YAML output give the
    /// display name (`author`) and the account ID (`author_account_id`).
    ///
    /// Each comment also has Jira's `jsdPublic` (`jsd_public` in JSON and
    /// YAML), where Jira gives it. It is `false` on an internal comment of a
    /// Service Management request. `true` does not mean that a customer can
    /// see the comment: Jira also gives it for a restricted comment, for an
    /// issue that is not a customer request and in other kinds of project.
    List(ListCommand),
    /// Reads a comment on a JIRA issue as JFM markdown or ADF JSON (mirrors the `jira_comment_read` MCP tool).
    ///
    /// `--section` outputs only the section under one heading of the comment,
    /// which `jira comment patch --section` takes back and `jira comment edit`
    /// refuses. It records a digest of the section's body, so that putting it
    /// back is refused if the section has changed since.
    Read(ReadCommand),
    /// Adds a comment to a JIRA issue (mirrors the `jira_comment` MCP tool with `action: add`).
    ///
    /// On an issue of a Jira Service Management project an ordinary comment is
    /// public: the request's customers can see it. The command reads the
    /// issue's project type first, warns of that, and sends nothing when the
    /// type cannot be read.
    ///
    /// `--internal` adds an internal comment through the Service Management
    /// API instead, as plain text: formatting is refused, and Jira formats any
    /// wiki markup in the text. It never falls back to an ordinary comment,
    /// and an issue that is not a customer request takes none. With an OAuth
    /// login it needs the `write:servicedesk-request` scope, which `jiraiya
    /// login` asks for only when `--scope` names it.
    Add(AddCommand),
    /// Edits an existing comment on a JIRA issue (mirrors the `jira_comment_edit` MCP tool).
    ///
    /// The updated comment it prints has Jira's `jsdPublic`, as `jsd_public`,
    /// where Jira gives it. `true` does not mean that a customer can see the
    /// comment (see `jira comment list --help`).
    Edit(EditCommand),
    /// Edits one section of a comment on a JIRA issue in place (mirrors the `jira_comment_patch` MCP tool).
    ///
    /// Replaces the body under a heading, appends to it, or replaces text,
    /// leaving the rest of the comment's ADF and its visibility restriction as
    /// they are. `--dry-run` shows the change as a diff.
    ///
    /// The comment is read again just before the update, and the edit refused
    /// if its body changed meanwhile. A section as `jira comment read
    /// --section` gives it can be put back, edited; replacing a section that
    /// has changed since it was read is refused unless
    /// `--overwrite-changed-section` is given.
    Patch(PatchCommand),
    /// Deletes a comment from a JIRA issue (mirrors the `jira_comment_delete` MCP tool).
    Delete(DeleteCommand),
}

impl CommentCommand {
    /// Executes the comment command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            CommentSubcommands::List(cmd) => cmd.execute().await,
            CommentSubcommands::Read(cmd) => cmd.execute().await,
            CommentSubcommands::Add(cmd) => cmd.execute().await,
            CommentSubcommands::Edit(cmd) => cmd.execute().await,
            CommentSubcommands::Patch(cmd) => cmd.execute().await,
            CommentSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists comments on a JIRA issue.
#[derive(Parser)]
pub struct ListCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,

    /// Maximum number of comments to return, the newest kept. Use 0 for
    /// unlimited.
    #[arg(long, default_value_t = 0)]
    pub limit: u32,

    /// Reads the bodies as Jira Server and Data Center wiki markup, as they
    /// are (`body_wiki` in JSON and YAML). Needed there; Jira Cloud has none.
    #[arg(long, value_enum)]
    pub format: Option<WikiFormat>,
}

impl ListCommand {
    /// Fetches and displays comments.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        match self.format {
            Some(WikiFormat::Wiki) => {
                wiki::run_list_comments(&client, &self.key, self.limit, &self.output).await
            }
            None => run_list_comments(&client, &self.key, self.limit, &self.output).await,
        }
    }
}

/// Reads a comment on a JIRA issue as JFM markdown or ADF JSON.
#[derive(Parser)]
pub struct ReadCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Comment ID to read.
    pub comment_id: String,

    /// Output file (writes to stdout if omitted).
    #[arg(long = "out-file", value_name = "PATH")]
    pub out_file: Option<String>,

    /// Output format. `wiki` gives the body as Jira Server and Data Center
    /// hold it, and works only there.
    #[arg(long, value_enum, default_value_t = JiraContentFormat::Jfm)]
    pub format: JiraContentFormat,

    /// `--section`, `--level` and `--occurrence`: reads one section of the
    /// comment's body.
    #[command(flatten)]
    pub section: PlainSectionArgs,
}

impl ReadCommand {
    /// Fetches the comment and outputs its body or section.
    pub async fn execute(self) -> Result<()> {
        self.dispatch(create_client).await
    }

    pub(super) async fn dispatch<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        let Some(format) = self.format.converted() else {
            if self.section.section.is_some() {
                anyhow::bail!("--format wiki reads the whole body: leave out --section");
            }
            let (client, _instance_url) = make_client()?;
            return wiki::run_read_comment(
                &client,
                &self.key,
                &self.comment_id,
                self.out_file.as_deref(),
            )
            .await;
        };
        let selector = self.section.selector(&format)?;
        let (client, instance_url) = make_client()?;
        run_read_comment(
            &client,
            &instance_url,
            &self.key,
            &self.comment_id,
            &format,
            selector.as_ref(),
            self.out_file.as_deref(),
        )
        .await
    }
}

/// Fetches comment `comment_id` on `key` and outputs its whole body or
/// `selector` section to `out_file` or standard output.
async fn run_read_comment(
    client: &AtlassianClient,
    instance_url: &str,
    key: &str,
    comment_id: &str,
    format: &ContentFormat,
    selector: Option<&SectionSelector>,
    out_file: Option<&str>,
) -> Result<()> {
    let comment = client.get_comment(key, comment_id).await?;
    if let Some(selector) = selector {
        let item = jira_content_item(key.to_string(), comment.body_adf);
        let target = JiraSectionTarget::Comment {
            comment_id: comment.id,
        };
        return output_section_for(&item, selector, &target, out_file, instance_url);
    }
    match format {
        ContentFormat::Jfm => {
            let mut text = match &comment.body_adf {
                Some(value) if !value.is_null() => {
                    let adf: AdfDocument =
                        serde_json::from_value(value.clone()).with_context(|| {
                            format!(
                                "Failed to parse ADF body of comment {} on {key}",
                                comment.id
                            )
                        })?;
                    adf_to_markdown(&adf)?
                }
                _ => String::new(),
            };
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            output_text(&text, Document::Text, out_file)?;
        }
        ContentFormat::Adf => {
            let adf = comment.body_adf.unwrap_or(serde_json::Value::Null);
            let text =
                serde_json::to_string_pretty(&adf).context("Failed to serialize ADF JSON")?;
            output_text(&text, Document::Json, out_file)?;
        }
    }
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }
    Ok(())
}

/// Adds a comment to a JIRA issue.
#[derive(Parser)]
#[command(mut_arg("visibility_type", visibility::type_help("comment")))]
pub struct AddCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `wiki` sends the input as it is, as the body of a
    /// comment on Jira Server or Data Center.
    #[arg(long, value_enum, default_value_t = JiraContentFormat::Jfm)]
    pub format: JiraContentFormat,

    /// Who may see the comment; unrestricted when omitted.
    #[command(flatten)]
    pub visibility: VisibilityArgs,

    /// Adds an internal comment, not shown to customers, to a Jira Service
    /// Management request. The body must be plain text.
    #[arg(
        long,
        conflicts_with_all = ["visibility_type", "visibility_value", "visibility_id"]
    )]
    pub internal: bool,

    /// Prints the request that would add the comment without sending it. Reads
    /// the issue's project type, and warns as the command would.
    #[arg(long)]
    pub dry_run: bool,

    #[arg(long, help = UPLOAD_IMAGES_HELP, conflicts_with = "internal")]
    pub upload_images: bool,
}

impl AddCommand {
    /// Reads input, embeds its images, converts it to ADF, and posts the
    /// comment.
    pub async fn execute(self) -> Result<()> {
        let file = self.file.as_deref();
        let Some(format) = self.format.converted() else {
            return self.execute_wiki(create_client).await;
        };
        let input = read_input(file)?;
        // An internal comment is plain text, so it embeds nothing.
        let embeds = matches!(format, ContentFormat::Jfm)
            && !self.internal
            && has_embeddable_images(&input, self.upload_images);
        let early = if embeds {
            None
        } else {
            Some(parse_comment_text(&input, file, &format)?)
        };
        let visibility = self.visibility.into_visibility("comment")?;
        let (client, _instance_url) = create_client()?;
        let adf = if let Some(adf) = early {
            adf
        } else {
            let store = JiraAttachmentStore::new(&client, &self.key);
            let (client, key, format) = (&client, self.key.as_str(), &format);
            let (visibility, internal) = (visibility.as_ref(), self.internal);
            let embedded = embed_input_images(
                &store,
                input,
                file,
                self.upload_images,
                self.dry_run,
                None,
                |preview| async move {
                    // As the dry run does: the checks of the comment, and of
                    // who on the issue would see it.
                    let adf = parse_comment_text(&preview, file, format)?;
                    NewComment::new(&adf, visibility, internal, Caller::Cli)?
                        .preview(client, key, Caller::Cli)
                        .await
                        .map(drop)
                },
            )
            .await?;
            parse_comment_text(&embedded.markdown, file, format)?
        };
        let comment = NewComment::new(&adf, visibility.as_ref(), self.internal, Caller::Cli)?;
        run_add_comment(
            &client,
            &self.key,
            &comment,
            self.dry_run,
            &mut std::io::stdout(),
        )
        .await
    }

    /// `--format wiki`: the input is the comment's body, as it is.
    pub(super) async fn execute_wiki<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        if self.internal || self.upload_images {
            anyhow::bail!(
                "--format wiki adds an ordinary comment of the input as it is: leave out \
                 --internal and --upload-images"
            );
        }
        let input = read_input(self.file.as_deref())?;
        let visibility = self.visibility.into_visibility("comment")?;
        let (client, _instance_url) = make_client()?;
        wiki::run_add_comment(
            &client,
            &self.key,
            &input,
            visibility.as_ref(),
            self.dry_run,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Edits an existing comment on a JIRA issue.
#[derive(Parser)]
#[command(
    mut_arg("visibility_type", visibility::type_help("comment")),
    mut_arg("clear_visibility", visibility::clear_help("comment"))
)]
pub struct EditCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Comment ID to edit.
    pub comment_id: String,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `wiki` sends the input as it is, as the body of a
    /// comment on Jira Server or Data Center.
    #[arg(long, value_enum, default_value_t = JiraContentFormat::Jfm)]
    pub format: JiraContentFormat,

    /// The restriction to set or remove; the comment's current one is kept
    /// when omitted.
    #[command(flatten)]
    pub visibility: VisibilityEditArgs,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,

    #[arg(long, help = NO_NOTIFY_UPLOAD_HELP)]
    pub no_notify: bool,
}

impl EditCommand {
    /// Reads input, embeds its images, converts it to ADF, and updates the
    /// comment.
    pub async fn execute(self) -> Result<()> {
        let file = self.file.as_deref();
        let Some(format) = self.format.converted() else {
            return self.execute_wiki(create_client).await;
        };
        let input = read_input(file)?;
        let embeds = matches!(format, ContentFormat::Jfm)
            && has_embeddable_images(&input, self.upload_images);
        let early = if embeds {
            None
        } else {
            // A comment that holds an `attachment:` reference may keep it.
            let stored = AttachmentRefs::read_stored(&AttachmentRefs::of_json(&input), || async {
                let (client, _instance_url) = create_client()?;
                let comment = client.get_comment(&self.key, &self.comment_id).await?;
                Ok(comment.body_adf)
            })
            .await?;
            Some(parse_comment_over(&input, file, &format, &stored)?)
        };
        let visibility = self.visibility.into_change("comment")?;
        let (client, _instance_url) = create_client()?;
        let client = client.with_edit_notifications(!self.no_notify);
        let adf = if let Some(adf) = early {
            adf
        } else {
            let store = JiraAttachmentStore::new(&client, &self.key);
            let (client, format) = (&client, &format);
            let (key, comment_id) = (self.key.as_str(), self.comment_id.as_str());
            let embedded = embed_input_images(
                &store,
                input,
                file,
                self.upload_images,
                false,
                None,
                |preview| async move {
                    parse_comment_text(&preview, file, format)?;
                    check_comment_editable(client, key, comment_id).await
                },
            )
            .await?;
            parse_comment_text(&embedded.markdown, file, format)?
        };
        run_edit_comment(
            &client,
            &self.key,
            &self.comment_id,
            &adf,
            visibility.as_ref(),
        )
        .await
    }

    /// `--format wiki`: the input is the comment's new body, as it is.
    pub(super) async fn execute_wiki<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        if self.upload_images {
            anyhow::bail!("--format wiki sends the input as it is: leave out --upload-images");
        }
        let input = read_input(self.file.as_deref())?;
        let visibility = self.visibility.into_change("comment")?;
        let (client, _instance_url) = make_client()?;
        let client = client.with_edit_notifications(!self.no_notify);
        wiki::run_edit_comment(
            &client,
            &self.key,
            &self.comment_id,
            &input,
            visibility.as_ref(),
        )
        .await
    }
}

/// Edits one section of a comment on a JIRA issue in place.
#[derive(Parser)]
pub struct PatchCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Comment ID to edit.
    pub comment_id: String,

    /// What to edit.
    #[command(flatten)]
    pub args: PatchArgs,

    /// Replaces a section with a read of it even though the section has
    /// changed since it was read, discarding what was changed. Without it
    /// such an edit (and its dry run) is refused.
    #[arg(long, conflicts_with_all = ["find", "append"])]
    pub overwrite_changed_section: bool,
}

impl PatchCommand {
    /// Edits the comment's body in place.
    pub async fn execute(self) -> Result<()> {
        self.dispatch(|| create_client().map(|(client, _)| client))
            .await
    }

    /// Runs the command, building a client with `make_client` once the edit
    /// has been read.
    async fn dispatch<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        self.dispatch_asking(make_client, &confirm_uploads, ask_on_terminal)
            .await
    }

    /// [`Self::dispatch`], putting the question before an upload to `approve`
    /// and the one before the edit to `confirm`.
    async fn dispatch_asking<F, C>(
        self,
        make_client: F,
        approve: ApproveUploads<'_>,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
        C: FnOnce(&str) -> Result<bool>,
    {
        let asked = self.args.edit(PatchProduct::Jira)?;
        let read = asked.read.clone();
        let client = make_client()?;
        client.require_jira_cloud("Editing a Jira comment", ServerDcGap::RichText)?;
        let instance_url = client.instance_url().to_string();
        let api = JiraCommentApi::new(client, self.comment_id);
        let current = api.get_content(&self.key).await?;
        let checks = PatchChecks {
            expected_version: None,
            on_detach: OnDetach::Allow,
            on_unknown_media: OnUnknownMedia::Refuse(None),
            on_editor_draft: OnEditorDraft::Refuse(None),
            stale_read: None,
            on_changed_section: if self.overwrite_changed_section {
                OnChangedSection::Overwrite
            } else {
                OnChangedSection::Refuse(Some("pass --overwrite-changed-section"))
            },
        };
        let target = api.jira_target();
        let store = JiraAttachmentStore::new(api.client(), &self.key);
        embed_and_run_patch(
            &api,
            &store,
            current,
            asked,
            &|current: &ContentItem, edit: &PatchEdit| {
                hold_to_read_for(read.as_ref(), current, &target, &instance_url, edit, checks)
            },
            "comment",
            &self.args,
            approve,
            confirm,
        )
        .await
    }
}

/// Deletes a comment from a JIRA issue.
#[derive(Parser)]
pub struct DeleteCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Comment ID to delete.
    pub comment_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the comment
    /// to name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = std::io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn std::io::BufRead + Send),
        writer: &mut (dyn std::io::Write + Send),
    ) -> Result<()> {
        path_segment("issue key", &self.key)?;
        path_segment("comment ID", &self.comment_id)?;
        if !self.force || self.dry_run {
            // Read the comment first, so the prompt and the dry run name it
            // and a missing ID fails here (rust-works/jiraiya#490).
            let target = client
                .comment_delete_target(&self.key, &self.comment_id)
                .await?;
            let prompt = format!("Delete {target}? [y/N] ");
            let dry_run_message = format!("Would delete {target}.");

            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &prompt,
                    dry_run_message: &dry_run_message,
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;

            match outcome {
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
            // Nothing is deleted if it was edited while the question waited
            // (rust-works/jiraiya#728).
            target.recheck(
                client
                    .comment_delete_target(&self.key, &self.comment_id)
                    .await,
            )?;
        }

        client.delete_comment(&self.key, &self.comment_id).await?;
        safe_writeln!(
            writer,
            "Deleted comment {} on {}.",
            self.comment_id,
            self.key
        )?;

        Ok(())
    }
}

/// Parses the input file into a validated ADF document. A blank body is
/// refused (see [`check_comment_body`]).
#[cfg(test)]
fn parse_comment_input(file: Option<&str>, format: ContentFormat) -> Result<ValidatedAdfDocument> {
    parse_comment_text(&read_input(file)?, file, &format)
}

/// Parses `input`, read from `file`, into a validated ADF document. A blank
/// body is refused (see [`check_comment_body`]).
fn parse_comment_text(
    input: &str,
    file: Option<&str>,
    format: &ContentFormat,
) -> Result<ValidatedAdfDocument> {
    parse_comment_over(input, file, format, &AttachmentRefs::default())
}

/// [`parse_comment_text`] of the new body of a comment that holds the
/// `attachment:` references in `stored`, which ADF input may keep.
fn parse_comment_over(
    input: &str,
    file: Option<&str>,
    format: &ContentFormat,
    stored: &AttachmentRefs,
) -> Result<ValidatedAdfDocument> {
    let validated: ValidatedAdfDocument = match format {
        ContentFormat::Jfm => body_to_validated_adf(input)?,
        ContentFormat::Adf => {
            refuse_view(input)?;
            let adf: AdfDocument =
                serde_json::from_str(input).context("Failed to parse ADF JSON input")?;
            ValidatedAdfDocument::try_new_over(adf, None, stored)?
        }
    };
    check_comment_body(&validated, &input_name(file))?;
    check_marks(&validated)?;
    Ok(validated)
}

/// Checks, before anything is uploaded for it, that comment `comment_id` of
/// `key` is there to be edited, on a site whose comments jiraiya can edit.
pub(crate) async fn check_comment_editable(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
) -> Result<()> {
    client.require_jira_cloud("Editing a Jira comment", ServerDcGap::RichText)?;
    client.get_comment(key, comment_id).await.map(drop)
}

/// Fetches and displays comments for an issue.
async fn run_list_comments(
    client: &AtlassianClient,
    key: &str,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let comments = client.get_comments(key, limit).await?;
    print_listing(&comments, output, || comments_listing(&comments))
}

/// Adds `comment` to an issue and reports it, or with `dry_run` shows the
/// request that would add it. Either warns when customers may see it.
async fn run_add_comment(
    client: &AtlassianClient,
    key: &str,
    comment: &NewComment<'_>,
    dry_run: bool,
    writer: &mut (dyn std::io::Write + Send),
) -> Result<()> {
    if dry_run {
        let preview = comment.preview(client, key, Caller::Cli).await?;
        let body =
            serde_json::to_string_pretty(&preview.body).context("Failed to render the request")?;
        safe_writeln!(
            writer,
            "{}\n\nPOST {}\n{}",
            terminal::line(&preview.outcome),
            terminal::line(&preview.path),
            terminal::json(&body)
        )?;
        return Ok(());
    }
    let message = comment.add(client, key, Caller::Cli).await?;
    safe_writeln!(writer, "{}", terminal::line(&message))?;
    Ok(())
}

/// What `comment add` (and the MCP `jira_comment` add, and a transition's
/// comment) reports: the new comment's ID and the restriction Jira says it
/// applied. A restriction that was asked for but is missing from Jira's
/// answer is an error, since the comment is then visible to everyone who can
/// see the issue, and so is one other than the restriction asked for; the
/// error names `caller`'s commands or tools as the fix.
pub(crate) fn comment_added_message(
    key: &str,
    created: &JiraComment,
    requested: Option<&JiraVisibility>,
    caller: Caller,
) -> Result<String> {
    let id = &created.id;
    check_visibility_applied(
        RestrictedItem::Comment,
        caller,
        &format!("added comment {id} to {key}"),
        created.visibility.as_ref(),
        requested
            .cloned()
            .map(JiraVisibilityChange::Restrict)
            .as_ref(),
    )?;
    Ok(match &created.visibility {
        Some(applied) => format!("Comment {id} added to {key} (restricted to {applied})."),
        None => format!("Comment {id} added to {key}."),
    })
}

/// Checks that an edited comment, as Jira returned it, has the restriction
/// change that was asked for: a restriction asked for but missing leaves the
/// comment visible to everyone who can see the issue, one other than asked
/// for may show it to the wrong people, and one asked to be removed but still
/// there leaves it hidden from them. The error names `caller`'s commands or
/// tools as the fix.
pub(crate) fn check_comment_edited(
    key: &str,
    updated: &JiraComment,
    change: Option<&JiraVisibilityChange>,
    caller: Caller,
) -> Result<()> {
    let id = &updated.id;
    check_visibility_applied(
        RestrictedItem::Comment,
        caller,
        &format!("updated comment {id} on {key}"),
        updated.visibility.as_ref(),
        change,
    )
}

/// Updates an existing comment on an issue, changing its restriction when
/// `visibility` is given.
async fn run_edit_comment(
    client: &AtlassianClient,
    key: &str,
    comment_id: &str,
    adf: &ValidatedAdfDocument,
    visibility: Option<&JiraVisibilityChange>,
) -> Result<()> {
    let updated = client
        .update_comment(key, comment_id, adf, visibility)
        .await?;
    check_comment_edited(key, &updated, visibility, Caller::Cli)?;
    safe_println!("Comment {comment_id} updated on {key}.");
    let yaml =
        terminal::stdout_yaml(&updated).context("Failed to serialize updated comment as YAML")?;
    print!("{yaml}");
    Ok(())
}

/// The comments as a listing: `table` shows a block for each; `csv` and
/// `plain` show a row for each, with the whole body.
fn comments_listing(comments: &[JiraComment]) -> Listing {
    // `JSD PUBLIC` is last, so that the columns before it keep their places.
    let columns = [
        "ID",
        "AUTHOR",
        "CREATED",
        "RESTRICTED TO",
        "BODY",
        "JSD PUBLIC",
    ];
    let rows = comments.iter().map(|comment| {
        let restriction = comment.visibility.as_ref().map(ToString::to_string);
        vec![
            Cell::new(&comment.id),
            Cell::new(&comment.author),
            Cell::new(&comment.created),
            Cell::new(restriction.unwrap_or_default()),
            Cell::new(format_comment_body(&comment.body_adf)),
            Cell::new(
                comment
                    .jsd_public
                    .map(|public| public.to_string())
                    .unwrap_or_default(),
            ),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).text(render_comments(comments))
}

/// Renders comments for display. Each header leads with the comment ID, which
/// `comment edit` takes.
fn render_comments(comments: &[JiraComment]) -> String {
    if comments.is_empty() {
        return "No comments.\n".to_string();
    }

    let blocks: Vec<String> = comments
        .iter()
        .map(|comment| {
            let restriction = comment
                .visibility
                .as_ref()
                .map(|v| format!(" | restricted to {v}"))
                .unwrap_or_default();
            // Jira's own name for it: `true` does not say that customers
            // can see the comment.
            let jsd_public = comment
                .jsd_public
                .map(|public| format!(" | jsdPublic: {public}"))
                .unwrap_or_default();
            let header = format!(
                "ID {} | {} | {}{restriction}{jsd_public}",
                comment.id,
                comment.author,
                format_timestamp(&comment.created),
            );
            format!(
                "--- {} ---\n{}\n",
                terminal::line(&header),
                format_comment_body(&comment.body_adf)
            )
        })
        .collect();
    blocks.join("\n")
}

/// Formats a comment body for display.
fn format_comment_body(body_adf: &Option<serde_json::Value>) -> String {
    match render_comment_body_jfm(body_adf.as_ref()) {
        Ok(Some(md)) => md,
        Ok(None) => "[empty]".to_string(),
        Err(_) => "[ADF content]".to_string(),
    }
}

/// Formats an ISO 8601 timestamp to a shorter display format.
fn format_timestamp(ts: &str) -> &str {
    // Return just the date+time portion (before the timezone offset or milliseconds)
    // e.g., "2026-04-01T10:00:00.000+0000" -> "2026-04-01T10:00:00"
    ts.split('.').next().unwrap_or(ts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_comment_audience::mount_project_type;
    use crate::atlassian::jira_types::{
        JiraReportedVisibility, JiraVisibilityTarget, JiraVisibilityType,
    };
    use crate::cli::atlassian::jira::visibility::CliVisibilityType;
    use std::fs;

    fn sample_comment(id: &str, author: &str, body_adf: Option<serde_json::Value>) -> JiraComment {
        JiraComment {
            id: id.to_string(),
            author: author.to_string(),
            author_account_id: None,
            body_adf,
            created: "2026-04-01T10:30:00.000+0000".to_string(),
            updated: None,
            visibility: None,
            jsd_public: None,
        }
    }

    // ── print_comments ─────────────────────────────────────────────

    #[test]
    fn a_comment_with_a_mark_jira_refuses_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("comment.md");
        std::fs::write(
            &file,
            ":::panel{type=info}\nSmall.\n{fontSize=small}\n:::\n",
        )
        .unwrap();
        let err = parse_comment_input(file.to_str(), ContentFormat::Jfm).unwrap_err();
        assert!(
            err.to_string()
                .contains("`fontSize` on a `paragraph` in a `panel`"),
            "{err}"
        );
    }

    #[test]
    fn comments_listing_without_comments() {
        let listing = comments_listing(&[]);
        assert_eq!(listing.table_view(), "No comments.\n");
        assert_eq!(
            listing.csv_view(),
            "\"ID\",AUTHOR,CREATED,RESTRICTED TO,BODY,JSD PUBLIC\r\n"
        );
    }

    #[test]
    fn comments_listing_with_adf_body() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hello world"}]}]
        });
        let comments = vec![sample_comment("1", "Alice", Some(adf))];
        assert_eq!(
            comments_listing(&comments).plain_view(),
            "1\tAlice\t2026-04-01T10:30:00.000+0000\t\tHello world\t\n"
        );
    }

    #[test]
    fn comments_listing_with_null_body() {
        let comments = vec![sample_comment("1", "Bob", None)];
        assert!(comments_listing(&comments).table_view().contains("[empty]"));
    }

    #[test]
    fn comments_listing_with_invalid_adf() {
        let invalid = serde_json::json!({"not": "adf"});
        let comments = vec![sample_comment("1", "Carol", Some(invalid))];
        assert!(comments_listing(&comments)
            .csv_view()
            .ends_with(",[ADF content],\r\n"));
    }

    #[test]
    fn comments_listing_orders_its_columns() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "First, \"quoted\""}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Second"}]}
            ]
        });
        let comments = vec![
            sample_comment("1", "Alice", Some(adf)),
            sample_comment("2", "Bob", None),
        ];
        let listing = comments_listing(&comments);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",AUTHOR,CREATED,RESTRICTED TO,BODY,JSD PUBLIC\r\n\
             1,Alice,2026-04-01T10:30:00.000+0000,,\"First, \"\"quoted\"\"\n\nSecond\",\r\n\
             2,Bob,2026-04-01T10:30:00.000+0000,,[empty],\r\n"
        );
        // A body's line breaks do not break a plain row.
        assert_eq!(listing.plain_view().lines().count(), 2);
    }

    #[test]
    fn rendered_comments_show_their_ids() {
        let comments = vec![
            sample_comment("10001", "Alice", None),
            sample_comment("10002", "Bob", None),
        ];
        assert_eq!(
            render_comments(&comments),
            "--- ID 10001 | Alice | 2026-04-01T10:30:00 ---\n[empty]\n\n\
             --- ID 10002 | Bob | 2026-04-01T10:30:00 ---\n[empty]\n"
        );
        assert_eq!(render_comments(&[]), "No comments.\n");
    }

    /// Jira's `jsdPublic` is shown under its own name, after the restriction
    /// that it does not reflect (rust-works/jiraiya#780).
    #[test]
    fn comments_listing_shows_jsd_public() {
        let mut restricted = sample_comment("1", "Alice", None);
        restricted.jsd_public = Some(true);
        restricted.visibility = Some(JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Administrators".to_string()),
            identifier: None,
        });
        let mut internal = sample_comment("2", "Bob", None);
        internal.jsd_public = Some(false);
        let comments = [restricted, internal];

        assert_eq!(
            render_comments(&comments),
            "--- ID 1 | Alice | 2026-04-01T10:30:00 | restricted to role Administrators | \
             jsdPublic: true ---\n[empty]\n\n\
             --- ID 2 | Bob | 2026-04-01T10:30:00 | jsdPublic: false ---\n[empty]\n"
        );
        assert_eq!(
            comments_listing(&comments).csv_view(),
            "\"ID\",AUTHOR,CREATED,RESTRICTED TO,BODY,JSD PUBLIC\r\n\
             1,Alice,2026-04-01T10:30:00.000+0000,role Administrators,[empty],true\r\n\
             2,Bob,2026-04-01T10:30:00.000+0000,,[empty],false\r\n"
        );
    }

    #[test]
    fn rendered_comments_show_their_restriction() {
        let mut by_name = sample_comment("10001", "Alice", None);
        by_name.visibility = Some(JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Administrators".to_string()),
            identifier: Some("Administrators".to_string()),
        });
        let mut by_id = sample_comment("10002", "Bob", None);
        by_id.visibility = Some(JiraReportedVisibility {
            ty: "group".to_string(),
            value: None,
            identifier: Some("0000-group-id".to_string()),
        });
        let mut unnamed = sample_comment("10003", "Carol", None);
        unnamed.visibility = Some(JiraReportedVisibility {
            ty: "group".to_string(),
            value: None,
            identifier: None,
        });
        assert_eq!(
            render_comments(&[by_name, by_id, unnamed]),
            "--- ID 10001 | Alice | 2026-04-01T10:30:00 | restricted to role Administrators ---\n\
             [empty]\n\n\
             --- ID 10002 | Bob | 2026-04-01T10:30:00 | restricted to group 0000-group-id ---\n\
             [empty]\n\n\
             --- ID 10003 | Carol | 2026-04-01T10:30:00 | restricted to group ? ---\n[empty]\n"
        );
    }

    #[test]
    fn listed_comment_json_carries_the_author_account_id_and_the_table_does_not() {
        let id = "123456:00000000-0000-0000-0000-00000000000a";
        let mut comment = sample_comment("10001", "Alice", None);
        assert_eq!(
            serde_json::to_value(&comment).unwrap()["author_account_id"],
            serde_json::Value::Null
        );
        comment.author_account_id = Some(id.to_string());
        let json = serde_json::to_value(&comment).unwrap();
        assert_eq!(json["author"], "Alice");
        assert_eq!(json["author_account_id"], id);
        let table = render_comments(&[comment]);
        assert!(table.starts_with("--- ID 10001 | Alice | "), "{table}");
        assert!(!table.contains(id), "{table}");
    }

    #[test]
    fn listed_comment_json_carries_visibility() {
        let mut comment = sample_comment("10001", "Alice", None);
        assert!(serde_json::to_value(&comment)
            .unwrap()
            .get("visibility")
            .is_none());
        comment.visibility = Some(JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Administrators".to_string()),
            identifier: None,
        });
        assert_eq!(
            serde_json::to_value(&comment).unwrap()["visibility"],
            serde_json::json!({"type": "role", "value": "Administrators"})
        );
    }

    // ── format_comment_body ─────────────────────────────────────────

    #[test]
    fn format_body_none() {
        assert_eq!(format_comment_body(&None), "[empty]");
    }

    #[test]
    fn format_body_valid_adf_with_text() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hello"}]}]
        });
        let result = format_comment_body(&Some(adf));
        assert_eq!(result, "Hello");
    }

    #[test]
    fn format_body_valid_adf_empty_content() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": []
        });
        let result = format_comment_body(&Some(adf));
        assert_eq!(result, "[empty]");
    }

    #[test]
    fn format_body_invalid_adf() {
        let invalid = serde_json::json!({"not": "adf"});
        assert_eq!(format_comment_body(&Some(invalid)), "[ADF content]");
    }

    // ── format_timestamp ───────────────────────────────────────────

    #[test]
    fn format_timestamp_with_millis() {
        assert_eq!(
            format_timestamp("2026-04-01T10:30:00.000+0000"),
            "2026-04-01T10:30:00"
        );
    }

    #[test]
    fn format_timestamp_without_millis() {
        assert_eq!(
            format_timestamp("2026-04-01T10:30:00"),
            "2026-04-01T10:30:00"
        );
    }

    #[test]
    fn format_timestamp_empty() {
        assert_eq!(format_timestamp(""), "");
    }

    // ── parse_comment_input ────────────────────────────────────────

    #[test]
    fn parse_input_raw_markdown() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        fs::write(&file_path, "Hello **world**\n").unwrap();

        let adf =
            parse_comment_input(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap();
        assert!(!adf.content.is_empty());
    }

    #[test]
    fn parse_input_jfm_with_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        let content =
            "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: Test\n---\n\nComment body\n";
        fs::write(&file_path, content).unwrap();

        let adf =
            parse_comment_input(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap();
        assert!(!adf.content.is_empty());
    }

    #[test]
    fn parse_input_jfm_never_sends_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        let parse = |content: &str| {
            fs::write(&file_path, content).unwrap();
            parse_comment_input(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap()
        };
        let body = parse("Comment body\n");
        let document =
            "---\ntype: jira\ninstance: https://org.atlassian.net\n---\n\nComment body\n";
        for input in [
            format!("\u{feff}{document}"),
            format!("\n{document}"),
            document.replace('\n', "\r\n"),
        ] {
            assert_eq!(parse(&input), body, "{input:?}");
        }
        // Markdown that starts with a rule is not a document.
        assert_eq!(parse("---\n\nComment body\n").content[0].node_type, "rule");
    }

    #[test]
    fn parse_input_adf_format() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let adf =
            parse_comment_input(Some(file_path.to_str().unwrap()), ContentFormat::Adf).unwrap();
        assert_eq!(adf.content.len(), 1);
    }

    #[test]
    fn parse_input_invalid_adf() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.json");
        fs::write(&file_path, "not json").unwrap();

        assert!(
            parse_comment_input(Some(file_path.to_str().unwrap()), ContentFormat::Adf).is_err()
        );
    }

    #[test]
    fn parse_input_jfm_rejects_invalid_adf_nesting() {
        // Issue #714: JFM that converts to invalid ADF (panel→expand) must
        // be rejected at parse time, before the API call.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.md");
        fs::write(
            &file_path,
            ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::",
        )
        .unwrap();
        let err =
            parse_comment_input(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    // ── CommentCommand dispatch ────────────────────────────────────

    #[test]
    fn comment_command_list_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::List(ListCommand {
                key: "PROJ-1".to_string(),
                output: OutputFormat::Table,
                limit: 0,
                format: None,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::List(_)));
    }

    #[test]
    fn comment_command_add_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
                file: None,
                format: JiraContentFormat::Jfm,
                visibility: VisibilityArgs::default(),
                internal: false,
                dry_run: false,
                upload_images: false,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Add(_)));
    }

    #[test]
    fn comment_command_edit_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Edit(EditCommand {
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                file: None,
                format: JiraContentFormat::Jfm,
                visibility: VisibilityEditArgs::default(),
                upload_images: false,
                no_notify: false,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Edit(_)));
    }

    #[test]
    fn comment_command_delete_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Delete(DeleteCommand {
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                force: false,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Delete(_)));
    }

    // ── visibility flags ───────────────────────────────────────────

    /// Parses `comment <args>` and returns the visibility change it asks
    /// for: an add's restriction as [`JiraVisibilityChange::Restrict`], an
    /// edit's as [`VisibilityEditArgs::into_change`] gives it (`Remove` for
    /// `--clear-visibility`), or an error from clap or from
    /// [`JiraVisibility::from_parts`].
    fn parsed_change(args: &[&str]) -> Result<Option<JiraVisibilityChange>> {
        let cmd =
            CommentCommand::try_parse_from(std::iter::once("comment").chain(args.iter().copied()))?;
        match cmd.command {
            CommentSubcommands::Add(add) => Ok(add
                .visibility
                .into_visibility("comment")?
                .map(JiraVisibilityChange::Restrict)),
            CommentSubcommands::Edit(edit) => edit.visibility.into_change("comment"),
            CommentSubcommands::List(_)
            | CommentSubcommands::Read(_)
            | CommentSubcommands::Patch(_)
            | CommentSubcommands::Delete(_) => Ok(None),
        }
    }

    fn restrict(ty: JiraVisibilityType, target: JiraVisibilityTarget) -> JiraVisibilityChange {
        JiraVisibilityChange::Restrict(JiraVisibility { ty, target })
    }

    #[test]
    fn a_role_cannot_be_given_by_id() {
        let err = parsed_change(&[
            "add",
            "PROJ-1",
            "--visibility-type",
            "role",
            "--visibility-id",
            "10002",
        ])
        .unwrap_err();
        assert!(err.to_string().contains("only a group can be given by ID"));
    }

    #[test]
    fn a_blank_name_or_id_is_refused() {
        for flags in [
            ["--visibility-type", "group", "--visibility-value", " "],
            ["--visibility-type", "group", "--visibility-id", ""],
        ] {
            let mut args = vec!["add", "PROJ-1"];
            args.extend(flags);
            let err = parsed_change(&args).unwrap_err();
            assert_eq!(
                err.to_string(),
                "the group to restrict the comment to is blank"
            );
        }
    }

    #[test]
    fn add_takes_a_role_name() {
        let change = parsed_change(&[
            "add",
            "PROJ-1",
            "--visibility-type",
            "role",
            "--visibility-value",
            "Administrators",
        ])
        .unwrap();
        assert_eq!(
            change,
            Some(restrict(
                JiraVisibilityType::Role,
                JiraVisibilityTarget::Name("Administrators".to_string())
            ))
        );
    }

    #[test]
    fn add_and_edit_take_a_group_id() {
        for args in [&["add", "PROJ-1"][..], &["edit", "PROJ-1", "100"][..]] {
            let mut full = args.to_vec();
            full.extend([
                "--visibility-type",
                "group",
                "--visibility-id",
                "0000-group-id",
            ]);
            assert_eq!(
                parsed_change(&full).unwrap(),
                Some(restrict(
                    JiraVisibilityType::Group,
                    JiraVisibilityTarget::Id("0000-group-id".to_string())
                ))
            );
        }
    }

    #[test]
    fn no_visibility_flags_mean_unrestricted() {
        assert!(parsed_change(&["add", "PROJ-1"]).unwrap().is_none());
        assert!(parsed_change(&["list", "PROJ-1"]).unwrap().is_none());
        assert!(parsed_change(&["edit", "PROJ-1", "100"]).unwrap().is_none());
    }

    #[test]
    fn visibility_flags_come_in_pairs() {
        for flags in [
            &["--visibility-type", "role"][..],
            &["--visibility-value", "Administrators"][..],
            &["--visibility-id", "0000-group-id"][..],
            &[
                "--visibility-type",
                "group",
                "--visibility-value",
                "a-group",
                "--visibility-id",
                "0000-group-id",
            ][..],
        ] {
            let mut args = vec!["add", "PROJ-1"];
            args.extend(flags);
            assert!(parsed_change(&args).is_err(), "{flags:?} should be refused");
        }
    }

    #[test]
    fn edit_clears_the_restriction_and_add_cannot() {
        assert_eq!(
            parsed_change(&["edit", "PROJ-1", "100", "--clear-visibility"]).unwrap(),
            Some(JiraVisibilityChange::Remove)
        );
        assert!(parsed_change(&["add", "PROJ-1", "--clear-visibility"]).is_err());
        let err = parsed_change(&[
            "edit",
            "PROJ-1",
            "100",
            "--clear-visibility",
            "--visibility-type",
            "role",
            "--visibility-value",
            "Administrators",
        ])
        .unwrap_err();
        assert!(err.to_string().contains("cannot be used with"), "{err}");
    }

    #[test]
    fn an_edit_must_have_the_restriction_change_asked_for() {
        let restricted = created_comment(Some(JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Administrators".to_string()),
            identifier: None,
        }));
        let public = created_comment(None);
        let restrict = JiraVisibilityChange::Restrict(role_visibility());
        let remove = JiraVisibilityChange::Remove;

        for (updated, change) in [
            (&public, None),
            (&restricted, None),
            (&restricted, Some(&restrict)),
            (&public, Some(&remove)),
        ] {
            check_comment_edited("PROJ-1", updated, change, Caller::Cli).unwrap();
        }
        let err =
            check_comment_edited("PROJ-1", &public, Some(&restrict), Caller::Cli).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira updated comment 10010 on PROJ-1 but did not restrict it to role \
             Administrators, so everyone who can see the issue can read it. Restrict it with \
             `jira comment edit` or remove it with `jira comment delete`"
        );
        let err =
            check_comment_edited("PROJ-1", &restricted, Some(&remove), Caller::Cli).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira updated comment 10010 on PROJ-1 but kept its restriction to role \
             Administrators, so only they can read it. Try clearing it again with `jira comment \
             edit --clear-visibility` or delete the comment with `jira comment delete`"
        );
        // A restriction other than the one asked for (#318).
        let developers = JiraVisibilityChange::Restrict(JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name("Developers".to_string()),
        });
        let err = check_comment_edited("PROJ-1", &restricted, Some(&developers), Caller::Cli)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira updated comment 10010 on PROJ-1 but restricted it to role Administrators, not \
             role Developers, so people it was meant to be hidden from may read it. Restrict it \
             with `jira comment edit` or remove it with `jira comment delete`"
        );
    }

    fn created_comment(visibility: Option<JiraReportedVisibility>) -> JiraComment {
        JiraComment {
            visibility,
            ..sample_comment("10010", "Me", None)
        }
    }

    fn role_visibility() -> JiraVisibility {
        JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name("Administrators".to_string()),
        }
    }

    #[test]
    fn added_message_names_the_comment_and_the_applied_restriction() {
        assert_eq!(
            comment_added_message("PROJ-1", &created_comment(None), None, Caller::Cli).unwrap(),
            "Comment 10010 added to PROJ-1."
        );
        let applied = JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Administrators".to_string()),
            identifier: Some("Administrators".to_string()),
        };
        assert_eq!(
            comment_added_message(
                "PROJ-1",
                &created_comment(Some(applied)),
                Some(&role_visibility()),
                Caller::Cli
            )
            .unwrap(),
            "Comment 10010 added to PROJ-1 (restricted to role Administrators)."
        );
    }

    #[test]
    fn added_message_fails_when_jira_dropped_the_restriction() {
        let err = comment_added_message(
            "PROJ-1",
            &created_comment(None),
            Some(&role_visibility()),
            Caller::Mcp,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("did not restrict it to role Administrators"),
            "{err}"
        );
        assert!(err.contains("comment 10010"), "{err}");
        // An MCP caller is pointed at the MCP tools.
        assert!(
            err.ends_with(
                "Restrict it with `jira_comment_edit` (`visibility`) or remove it with \
                 `jira_comment_delete`"
            ),
            "{err}"
        );
    }

    #[test]
    fn added_message_fails_when_jira_applied_another_restriction() {
        let developers = JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some("Developers".to_string()),
            identifier: Some("Developers".to_string()),
        };
        let err = comment_added_message(
            "PROJ-1",
            &created_comment(Some(developers)),
            Some(&role_visibility()),
            Caller::Cli,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "Jira added comment 10010 to PROJ-1 but restricted it to role Developers, not role \
                 Administrators, so people it was meant to be hidden from"
            ),
            "{err}"
        );
    }

    #[test]
    fn requested_visibility_displays_its_target() {
        assert_eq!(role_visibility().to_string(), "role Administrators");
        let group = JiraVisibility {
            ty: JiraVisibilityType::Group,
            target: JiraVisibilityTarget::Id("0000-group-id".to_string()),
        };
        assert_eq!(group.to_string(), "group ID 0000-group-id");
    }

    // ── run_list_comments / run_add_comment ────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_list_comments_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "maxResults": 100,
                    "total": 1,
                    "comments": [{
                        "id": "1",
                        "author": {"displayName": "Alice"},
                        "created": "2026-04-01T10:00:00.000+0000",
                        "body": null
                    }]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_list_comments(&client, "PROJ-1", 0, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_list_comments_json_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"startAt": 0, "maxResults": 100, "total": 0, "comments": []}),
            ))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_comments(&client, "PROJ-1", 0, &OutputFormat::Json)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_list_comments_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_comments(&client, "NOPE-1", 0, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_list_comments_respects_limit() {
        let server = wiremock::MockServer::start().await;
        // Only a single page request is expected when limit=2
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::query_param("maxResults", "2"))
            .and(wiremock::matchers::query_param("startAt", "0"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0,
                    "maxResults": 2,
                    "total": 10,
                    "comments": [
                        {"id": "1", "author": {"displayName": "A"}, "body": null, "created": "2026-04-01T10:00:00.000+0000"},
                        {"id": "2", "author": {"displayName": "B"}, "body": null, "created": "2026-04-02T10:00:00.000+0000"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_comments(&client, "PROJ-1", 2, &OutputFormat::Json)
            .await
            .is_ok());
    }

    /// Adds an ordinary comment through the command's seam.
    async fn add_ordinary(
        client: &AtlassianClient,
        key: &str,
        adf: &ValidatedAdfDocument,
        visibility: Option<&JiraVisibility>,
    ) -> Result<()> {
        let comment = NewComment::Ordinary { adf, visibility };
        run_add_comment(client, key, &comment, false, &mut Vec::new()).await
    }

    /// `--internal` posts through the Service Management API, and `--dry-run`
    /// shows that request without sending it (rust-works/jiraiya#757).
    #[tokio::test]
    async fn run_add_comment_internal_and_its_dry_run() {
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/servicedeskapi/request/SD-1/comment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "9", "public": false})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let adf = body_to_validated_adf("team only").unwrap();
        let comment = NewComment::new(&adf, None, true, Caller::Cli).unwrap();

        let mut out = Vec::new();
        run_add_comment(&client, "SD-1", &comment, true, &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("An internal comment would be added to SD-1."),
            "{out}"
        );
        assert!(
            out.contains("POST /rest/servicedeskapi/request/SD-1/comment\n"),
            "{out}"
        );
        assert!(out.contains("\"public\": false"), "{out}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());

        let mut out = Vec::new();
        run_add_comment(&client, "SD-1", &comment, false, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Internal comment 9 added to SD-1.\n"
        );
    }

    /// A dry run of an ordinary comment on a service project warns and sends
    /// nothing (rust-works/jiraiya#757).
    #[tokio::test]
    async fn run_add_comment_dry_run_warns_on_a_service_project() {
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        let client = mock_client(&server.uri());
        let adf = body_to_validated_adf("note").unwrap();
        let comment = NewComment::Ordinary {
            adf: &adf,
            visibility: None,
        };
        let mut out = Vec::new();
        let (result, warned) = crate::atlassian::warnings::collect(run_add_comment(
            &client, "SD-1", &comment, true, &mut out,
        ))
        .await;
        result.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("A comment would be added to SD-1."),
            "{out}"
        );
        assert!(
            out.contains("POST /rest/api/3/issue/SD-1/comment\n"),
            "{out}"
        );
        assert!(
            warned[0].contains("an ordinary comment is public"),
            "{warned:?}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A dry run that cannot be printed is an error.
    #[tokio::test]
    async fn run_add_comment_dry_run_reports_a_failed_write() {
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "SD-1", "software").await;
        let client = mock_client(&server.uri());
        let adf = body_to_validated_adf("note").unwrap();
        let comment = NewComment::Ordinary {
            adf: &adf,
            visibility: None,
        };
        let mut writer = crate::test_support::failing_io::FailingWriter;
        let err = run_add_comment(&client, "SD-1", &comment, true, &mut writer)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("simulated write failure"),
            "{err:#}"
        );
    }

    /// `--internal` refuses a restriction at the command line.
    #[test]
    fn internal_conflicts_with_a_restriction() {
        let parse = |args: &[&str]| {
            AddCommand::try_parse_from(std::iter::once("add").chain(args.iter().copied()))
        };
        assert!(parse(&["PROJ-1", "--internal", "--dry-run"]).is_ok());
        let refused = parse(&[
            "PROJ-1",
            "--internal",
            "--visibility-type",
            "role",
            "--visibility-value",
            "Developers",
        ])
        .err()
        .map(|err| err.kind());
        assert_eq!(refused, Some(clap::error::ErrorKind::ArgumentConflict));
    }

    #[tokio::test]
    async fn run_add_comment_success() {
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "100"})),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        assert!(add_ordinary(&client, "PROJ-1", &adf, None).await.is_ok());
    }

    #[tokio::test]
    async fn run_add_comment_with_visibility_sends_payload() {
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        let adf = ValidatedAdfDocument::empty();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "body": serde_json::to_value(&adf).unwrap(),
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "visibility": {
                        "type": "role",
                        "value": "Administrators",
                        "identifier": "Administrators"
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        add_ordinary(&client, "PROJ-1", &adf, Some(&role_visibility()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_add_comment_fails_when_jira_drops_the_restriction() {
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "100"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        let err = add_ordinary(&client, "PROJ-1", &adf, Some(&role_visibility()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("did not restrict it"));
    }

    #[tokio::test]
    async fn run_add_comment_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        let err = add_ordinary(&client, "PROJ-1", &adf, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── run_edit_comment ────────────────────────────────────────────

    #[tokio::test]
    async fn run_edit_comment_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "author": {"displayName": "Me"},
                    "created": "2026-04-01T10:00:00.000+0000",
                    "updated": "2026-05-10T12:00:00.000+0000",
                    "body": null
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        assert!(run_edit_comment(&client, "PROJ-1", "100", &adf, None)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_edit_comment_with_visibility_sends_payload() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "author": {"displayName": "Me"},
                    "created": "2026-04-01T10:00:00.000+0000",
                    "updated": "2026-05-10T12:00:00.000+0000",
                    "body": null,
                    "visibility": {"type": "role", "value": "Administrators"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        let visibility = JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name("Administrators".to_string()),
        };
        run_edit_comment(
            &client,
            "PROJ-1",
            "100",
            &adf,
            Some(&JiraVisibilityChange::Restrict(visibility)),
        )
        .await
        .unwrap();
    }

    /// `comment edit` fails, naming the comment, when Jira keeps a
    /// restriction other than the one asked for (#318).
    #[tokio::test]
    async fn run_edit_comment_fails_when_jira_applies_another_restriction() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "body": null,
                    "visibility": {"type": "role", "value": "Developers"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        let err = run_edit_comment(
            &client,
            "PROJ-1",
            "100",
            &adf,
            Some(&JiraVisibilityChange::Restrict(role_visibility())),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with(
                "Jira updated comment 100 on PROJ-1 but restricted it to role Developers, not \
                 role Administrators"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_edit_comment_forbidden() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "errorMessages": ["You do not have permission to edit this comment"]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        let err = run_edit_comment(&client, "PROJ-1", "100", &adf, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("403"));
        assert!(msg.contains("permission to edit"));
    }

    #[tokio::test]
    async fn run_edit_comment_not_found() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/9999",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errorMessages": ["Comment not found"]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let adf = ValidatedAdfDocument::empty();
        let err = run_edit_comment(&client, "PROJ-1", "9999", &adf, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("404"));
        assert!(msg.contains("Comment not found"));
    }

    // ── DeleteCommand ──────────────────────────────────────────────

    #[tokio::test]
    async fn delete_comment_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Deleted comment 100 on PROJ-1."));
    }

    /// A server holding comment 100 on PROJ-1, for the read a delete's
    /// prompt and dry run make (rust-works/jiraiya#490).
    async fn server_with_comment() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/issue/PROJ-1/comment/100",
            serde_json::json!({
                "id": "100",
                "author": {"displayName": "A User"},
                "created": "2026-11-01T10:00:00.000+0000"
            }),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn delete_comment_dry_run_names_the_comment_and_deletes_nothing() {
        let server = server_with_comment().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(
            out,
            "Would delete comment 100 on PROJ-1 (by A User, 2026-11-01).\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a dry run of a comment that does not exist
    /// fails, rather than saying it would delete it.
    #[tokio::test]
    async fn delete_comment_dry_run_of_a_missing_comment_fails() {
        let server = wiremock::MockServer::start().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "99999".to_string(),
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Comment 99999 on PROJ-1 does not exist"),
            "{err}"
        );
        assert!(output.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_comment_prompt_yes_calls_delete() {
        let server = server_with_comment().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Delete comment 100 on PROJ-1 (by A User, 2026-11-01)? [y/N] "));
        assert!(out.contains("Deleted comment 100 on PROJ-1."));
    }

    #[tokio::test]
    async fn delete_comment_prompt_no_makes_no_delete() {
        // Only the read is mounted: a DELETE would fail.
        let server = server_with_comment().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Cancelled."));
        assert!(!out.contains("Deleted comment"));
    }

    /// Dry-run with a failing writer covers the `?` on the guard call.
    #[tokio::test]
    async fn delete_comment_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = server_with_comment().await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Force + a failing writer covers the `?` on the post-success writeln.
    #[tokio::test]
    async fn delete_comment_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[tokio::test]
    async fn delete_comment_force_propagates_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    /// Drives the `Delete` dispatch arm and `DeleteCommand::execute`'s
    /// create_client + stdin/stdout wiring (`--force` skips the prompt).
    #[tokio::test]
    async fn comment_command_execute_delete_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        CommentCommand {
            command: CommentSubcommands::Delete(DeleteCommand {
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    fn role_args() -> VisibilityArgs {
        VisibilityArgs {
            visibility_type: Some(CliVisibilityType::Role),
            visibility_value: Some("Administrators".to_string()),
            visibility_id: None,
        }
    }

    /// A server that accepts one edit of comment 100 on PROJ-1, with a body
    /// matching `expected`, and answers with the `visibility` it was sent.
    async fn mount_edit(expected: serde_json::Value) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        let response = serde_json::json!({
            "id": "100", "body": null, "visibility": expected["visibility"].clone()
        });
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .and(wiremock::matchers::body_partial_json(expected))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    /// Edits comment 100 on PROJ-1 through the command, with `visibility`.
    async fn execute_edit(visibility: VisibilityEditArgs) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.md");
        fs::write(&file, "Revised note").unwrap();
        CommentCommand {
            command: CommentSubcommands::Edit(EditCommand {
                key: "PROJ-1".to_string(),
                comment_id: "100".to_string(),
                file: Some(file.to_str().unwrap().to_string()),
                format: JiraContentFormat::Jfm,
                visibility,
                upload_images: false,
                no_notify: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    /// `comment add` sends the restriction its flags ask for.
    #[tokio::test]
    async fn comment_command_execute_add_sends_visibility() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_project_type(&server, "PROJ-1", "software").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "visibility": {"type": "role", "value": "Administrators"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.md");
        fs::write(&file, "Internal note").unwrap();
        CommentCommand {
            command: CommentSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
                file: Some(file.to_str().unwrap().to_string()),
                format: JiraContentFormat::Jfm,
                visibility: role_args(),
                internal: false,
                dry_run: false,
                upload_images: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    /// `comment edit` sends the restriction its flags ask for.
    #[tokio::test]
    async fn comment_command_execute_edit_sends_visibility() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = mount_edit(
            serde_json::json!({"visibility": {"type": "role", "value": "Administrators"}}),
        )
        .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        execute_edit(VisibilityEditArgs {
            restrict: role_args(),
            clear_visibility: false,
        })
        .await;
    }

    /// `comment edit --clear-visibility` sends `"visibility": null`.
    #[tokio::test]
    async fn comment_command_execute_edit_clears_visibility() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = mount_edit(serde_json::json!({"visibility": null})).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        execute_edit(VisibilityEditArgs {
            clear_visibility: true,
            ..VisibilityEditArgs::default()
        })
        .await;
    }

    /// A rendered read is refused in either format, and the refusal says what
    /// it is rather than that it is not JSON (rust-works/jiraiya#448).
    #[test]
    fn a_rendered_read_is_not_a_comment() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rendered.md");
        std::fs::write(
            &file,
            "---\ntype: confluence-rendered\nread_only: true\n---\n\ntext\n",
        )
        .unwrap();

        for format in [ContentFormat::Jfm, ContentFormat::Adf] {
            let error = parse_comment_input(file.to_str(), format).unwrap_err();
            assert!(
                error.to_string().contains("rendered, read-only view"),
                "{error:#}"
            );
        }
    }

    /// Issue rust-works/jiraiya#633: `add` and `edit` refuse a blank body,
    /// naming its file, before any request.
    #[tokio::test]
    async fn comment_commands_refuse_a_blank_body_before_any_request() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.md");
        let path = || Some(file.to_str().unwrap().to_string());

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for body in ["", " \n\t\n"] {
            fs::write(&file, body).unwrap();
            for command in [
                CommentSubcommands::Add(AddCommand {
                    key: "PROJ-1".to_string(),
                    file: path(),
                    format: JiraContentFormat::Jfm,
                    visibility: VisibilityArgs::default(),
                    internal: false,
                    dry_run: false,
                    upload_images: false,
                }),
                CommentSubcommands::Edit(EditCommand {
                    key: "PROJ-1".to_string(),
                    comment_id: "100".to_string(),
                    file: path(),
                    format: JiraContentFormat::Jfm,
                    visibility: VisibilityEditArgs::default(),
                    upload_images: false,
                    no_notify: false,
                }),
            ] {
                let error = CommentCommand { command }.execute().await.unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!(
                        "The comment body from file {} is blank: it holds no text or other \
                         content, so nothing was sent",
                        file.display()
                    )
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// rust-works/jiraiya#728: nothing is deleted when the comment changed while
    /// the question waited.
    #[tokio::test]
    async fn a_comment_changed_while_asked_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/issue/PROJ-1/comment/100",
            serde_json::json!({"id": "100", "body": crate::test_support::paragraph_body("As asked.")}),
            serde_json::json!({"id": "100", "body": crate::test_support::paragraph_body("Edited.")}),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Comment 100 on PROJ-1 was not deleted: its body changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    async fn mount_sectioned_comment(server: &wiremock::MockServer) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let comment = serde_json::json!({
            "id": "10010",
            "author": {"displayName": "Alice", "accountId": "acc-1"},
            "created": "2026-01-01T00:00:00.000+0000",
            "visibility": {"type": "role", "value": "Administrators"},
            "body": crate::test_support::sectioned_body()
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment.clone()))
            .mount(server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_comment_is_read_whole_or_by_section_and_patched_preserving_visibility() {
        use crate::test_support::{put_bodies, sectioned_body};

        let server = wiremock::MockServer::start().await;
        mount_sectioned_comment(&server).await;
        let uri = server.uri();
        let make_pair = || Ok((AtlassianClient::new(&uri, "u@t.com", "token")?, uri.clone()));
        let make_client = || AtlassianClient::new(&uri, "u@t.com", "token");
        let dir = tempfile::tempdir().unwrap();

        // Whole comment read as JFM and ADF (plus stdout without `--out-file`).
        let whole_md = dir.path().join("whole.md");
        ReadCommand::try_parse_from([
            "read",
            "PROJ-1",
            "10010",
            "--out-file",
            whole_md.to_str().unwrap(),
        ])
        .unwrap()
        .dispatch(make_pair)
        .await
        .unwrap();
        let md = std::fs::read_to_string(&whole_md).unwrap();
        assert_eq!(md, "## Install\n\nRun it.\n\n## Usage\n\nCall it.\n");

        let whole_adf = dir.path().join("whole.json");
        ReadCommand::try_parse_from([
            "read",
            "PROJ-1",
            "10010",
            "--format",
            "adf",
            "--out-file",
            whole_adf.to_str().unwrap(),
        ])
        .unwrap()
        .dispatch(make_pair)
        .await
        .unwrap();
        let adf_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&whole_adf).unwrap()).unwrap();
        assert_eq!(adf_json, sectioned_body());

        ReadCommand::try_parse_from(["read", "PROJ-1", "10010"])
            .unwrap()
            .dispatch(make_pair)
            .await
            .unwrap();

        // Section read -> refused by `comment edit` -> accepted by `comment patch`.
        let sec_path = dir.path().join("section.md");
        let sec_str = sec_path.to_str().unwrap();
        ReadCommand::try_parse_from([
            "read",
            "PROJ-1",
            "10010",
            "--section",
            "Install",
            "--out-file",
            sec_str,
        ])
        .unwrap()
        .dispatch(make_pair)
        .await
        .unwrap();
        let sec_doc = std::fs::read_to_string(&sec_path).unwrap();
        assert!(
            sec_doc.contains("key: PROJ-1\ncomment_id: '10010'\nsection: '## Install'\n"),
            "{sec_doc}"
        );

        let edit_err = parse_comment_input(Some(sec_str), ContentFormat::Jfm).unwrap_err();
        assert!(
            format!("{edit_err:#}").contains("a read of one section, not a whole body"),
            "{edit_err:#}"
        );
        assert!(put_bodies(&server).await.is_empty());

        // Dry run and unchanged send nothing.
        PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            sec_str,
            "--section",
            "Install",
            "--force",
        ])
        .unwrap()
        .dispatch(make_client)
        .await
        .unwrap();
        assert!(put_bodies(&server).await.is_empty());

        std::fs::write(&sec_path, sec_doc.replace("Run it.", "Ship it.")).unwrap();
        PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            sec_str,
            "--section",
            "Install",
            "--dry-run",
        ])
        .unwrap()
        .dispatch(make_client)
        .await
        .unwrap();
        assert!(put_bodies(&server).await.is_empty());

        PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            sec_str,
            "--section",
            "Install",
            "--force",
        ])
        .unwrap()
        .dispatch(make_client)
        .await
        .unwrap();

        let sent = put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        let mut expected = sectioned_body();
        expected["content"][1]["content"][0]["text"] = serde_json::json!("Ship it.");
        // `visibility` is omitted on PUT so Jira preserves the comment's restriction.
        assert_eq!(sent[0], serde_json::json!({"body": expected}));

        // Stale digest refused without `--overwrite-changed-section`, allowed with it.
        let (before, after) = sec_doc.split_once("digest: sha256:").unwrap();
        let stale = format!("{before}digest: sha256:0{after}").replace("Run it.", "Ship it.");
        std::fs::write(&sec_path, stale).unwrap();
        let stale_err = PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            sec_str,
            "--section",
            "Install",
            "--force",
        ])
        .unwrap()
        .dispatch(make_client)
        .await
        .unwrap_err()
        .to_string();
        assert!(
            stale_err.contains("comment 10010 on PROJ-1 being replaced has changed")
                && stale_err.ends_with("pass --overwrite-changed-section"),
            "{stale_err}"
        );
        assert_eq!(put_bodies(&server).await.len(), 1);

        PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            sec_str,
            "--section",
            "Install",
            "--overwrite-changed-section",
            "--force",
        ])
        .unwrap()
        .dispatch(make_client)
        .await
        .unwrap();
        assert_eq!(put_bodies(&server).await.len(), 2);

        // PAT is refused before any request.
        let pat_server = wiremock::MockServer::start().await;
        let pat_cmd = PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            "--find",
            "Call",
            "--replace",
            "Use",
            "--force",
        ])
        .unwrap();
        let pat_err = pat_cmd
            .dispatch(|| Ok(crate::test_support::pat_client(&pat_server.uri())))
            .await
            .unwrap_err();
        assert!(
            pat_err
                .to_string()
                .contains("not supported on Jira Server/Data Center"),
            "{pat_err}"
        );
        assert!(pat_server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn comment_command_execute_dispatches_read_and_patch() {
        let _home = crate::test_support::HomeGuard::new();
        let read_err = CommentCommand::try_parse_from(["comment", "read", "PROJ-1", "10010"])
            .unwrap()
            .execute()
            .await
            .unwrap_err()
            .to_string();
        assert!(
            read_err.contains("credentials not configured"),
            "{read_err}"
        );
        let patch_err = CommentCommand::try_parse_from([
            "comment",
            "patch",
            "PROJ-1",
            "10010",
            "--find",
            "Call",
            "--replace",
            "Use",
            "--dry-run",
        ])
        .unwrap()
        .execute()
        .await
        .unwrap_err()
        .to_string();
        assert!(
            patch_err.contains("credentials not configured"),
            "{patch_err}"
        );
    }

    #[test]
    fn comment_patch_overwrite_changed_section_goes_with_replace_only() {
        assert!(
            PatchCommand::try_parse_from([
                "patch",
                "PROJ-1",
                "10010",
                "--section",
                "S",
                "--overwrite-changed-section"
            ])
            .unwrap()
            .overwrite_changed_section
        );
        assert!(PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            "--section",
            "S",
            "--append",
            "--overwrite-changed-section"
        ])
        .is_err());
        assert!(PatchCommand::try_parse_from([
            "patch",
            "PROJ-1",
            "10010",
            "--find",
            "a",
            "--replace",
            "b",
            "--overwrite-changed-section"
        ])
        .is_err());
    }

    #[tokio::test]
    async fn run_read_comment_handles_empty_and_invalid_body() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10010",
                "body": null
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/comment/10011"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10011",
                "body": {"type": "doc", "content": "not-an-array"}
            })))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("empty.md");
        run_read_comment(
            &client,
            &server.uri(),
            "PROJ-1",
            "10010",
            &ContentFormat::Jfm,
            None,
            Some(out.to_str().unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "");

        let out_adf = dir.path().join("empty.json");
        run_read_comment(
            &client,
            &server.uri(),
            "PROJ-1",
            "10010",
            &ContentFormat::Adf,
            None,
            Some(out_adf.to_str().unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&out_adf).unwrap().trim(), "null");

        let err = run_read_comment(
            &client,
            &server.uri(),
            "PROJ-1",
            "10011",
            &ContentFormat::Jfm,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to parse ADF body of comment 10011 on PROJ-1"),
            "{err}"
        );
    }

    // ── --upload-images checks before uploading (issue #891) ────────

    use crate::test_support::image_upload;

    /// The writes `jira comment add` (or with `comment_id`, `edit`) of
    /// `content` with `--upload-images` made, and its result.
    #[allow(clippy::future_not_send)]
    async fn comment_uploading(
        content: &str,
        comment_id: Option<&str>,
    ) -> (Result<()>, Vec<String>) {
        let server = image_upload::jira().await;
        let (_dir, file) = image_upload::body_file(content);
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let command = match comment_id {
            None => vec!["add", "PROJ-1", &file, "--upload-images"],
            Some(id) => vec!["edit", "PROJ-1", id, &file, "--upload-images"],
        };
        let result = match comment_id {
            None => AddCommand::try_parse_from(command).unwrap().execute().await,
            Some(_) => {
                EditCommand::try_parse_from(command)
                    .unwrap()
                    .execute()
                    .await
            }
        };
        (result, image_upload::writes(&server).await)
    }

    #[tokio::test]
    async fn a_comment_that_is_refused_uploads_nothing() {
        let invalid = format!("![s](shot.png)\n\n{}\n", image_upload::INVALID_BODY);
        for comment_id in [None, Some("10")] {
            let (result, writes) = comment_uploading(&invalid, comment_id).await;
            result.unwrap_err();
            assert!(writes.is_empty(), "{writes:?}");
        }
    }

    #[tokio::test]
    async fn an_edit_of_a_comment_that_is_not_there_uploads_nothing() {
        let (result, writes) = comment_uploading("![s](shot.png)\n", Some("99")).await;
        result.unwrap_err();
        assert!(writes.is_empty(), "{writes:?}");
    }

    #[tokio::test]
    async fn no_notify_is_asked_of_the_edit_and_not_of_the_upload() {
        let server = image_upload::jira().await;
        let (_dir, file) = image_upload::body_file("![s](shot.png)\n");
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let command = [
            "edit",
            "PROJ-1",
            "10",
            &file,
            "--upload-images",
            "--no-notify",
        ];
        EditCommand::try_parse_from(command)
            .unwrap()
            .execute()
            .await
            .unwrap();
        assert_eq!(
            image_upload::writes(&server).await,
            [
                "POST /rest/api/3/issue/PROJ-1/attachments",
                "PUT /rest/api/3/issue/PROJ-1/comment/10?notifyUsers=false",
            ]
        );
    }

    #[tokio::test]
    async fn a_comment_that_is_accepted_uploads_then_writes() {
        for (comment_id, write) in [
            (None, "POST /rest/api/3/issue/PROJ-1/comment"),
            (Some("10"), "PUT /rest/api/3/issue/PROJ-1/comment/10"),
        ] {
            let (result, writes) = comment_uploading("![s](shot.png)\n", comment_id).await;
            result.unwrap();
            assert_eq!(writes, ["POST /rest/api/3/issue/PROJ-1/attachments", write]);
        }
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[test]
    fn a_comment_with_an_attachment_image_is_refused() {
        let adf = crate::test_support::broken_image_body().to_string();
        for (format, input) in [
            (ContentFormat::Jfm, "![a](attachment:a.png)\n"),
            (ContentFormat::Adf, adf.as_str()),
        ] {
            let err = parse_comment_text(input, None, &format).unwrap_err();
            assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        }
        let stored = AttachmentRefs::of_json(&adf);
        parse_comment_over(&adf, None, &ContentFormat::Adf, &stored).unwrap();
    }

    #[tokio::test]
    async fn a_comment_edit_keeps_the_attachment_image_the_comment_holds() {
        let stored = crate::test_support::broken_image_body();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "100", "body": stored})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/comment/100",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "100"})),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("comment.json");
        std::fs::write(&file, stored.to_string()).unwrap();
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        EditCommand {
            key: "PROJ-1".to_string(),
            comment_id: "100".to_string(),
            file: Some(file.to_str().unwrap().to_string()),
            format: JiraContentFormat::Adf,
            visibility: VisibilityEditArgs::default(),
            upload_images: false,
            no_notify: false,
        }
        .execute()
        .await
        .unwrap();
        assert_eq!(crate::test_support::put_bodies(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_comment_section_edit_embeds_an_attachment_of_the_issue() {
        // Issue rust-works/jiraiya#937.
        use crate::test_support::image_upload::{self, body_file, writes, OLD_ISSUE_MEDIA_ID};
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
        for (markdown, sends) in [
            ("![n](attachment:none.png)\n", false),
            ("![o](attachment:old.png)\n", true),
        ] {
            let (_dir, file) = body_file(markdown);
            let cmd = PatchCommand::try_parse_from([
                "patch",
                "PROJ-1",
                "10",
                file.as_str(),
                "--section",
                "Usage",
                "--force",
            ])
            .unwrap();
            let result = cmd
                .dispatch(|| AtlassianClient::new(&server.uri(), "u@t.com", "token"))
                .await;
            assert_eq!(result.is_ok(), sends, "{result:?}");
        }
        assert_eq!(
            writes(&server).await,
            ["PUT /rest/api/3/issue/PROJ-1/comment/10"]
        );
        let requests = server.received_requests().await.unwrap();
        let sent = requests
            .iter()
            .find(|r| r.method == wiremock::http::Method::PUT)
            .unwrap();
        let sent = String::from_utf8(sent.body.clone()).unwrap();
        assert!(sent.contains(OLD_ISSUE_MEDIA_ID), "{sent}");
    }
}
